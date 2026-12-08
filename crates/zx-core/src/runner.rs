//! 循环外的运行级控制（pi 的 coding-agent AgentSession 的一个小子集）。
//!
//! 循环在第一个 provider 错误处停止；这一层决定是否重试，以会话作为模型上下文的来源，并执行请求数、
//! 时间与 token 的上限。[`Session`](crate::session::Session) 持有运行器，每次借给一个运行。
//!
//! - `step_loop`：运行每次尝试运行一次的循环，以及它运行所用的内容（`LoopConfig`，
//!   由 agent 为每个会话装配）
//! - `accounting`：一次运行跨各次尝试的花费与预算；每次尝试的循环向它计入
//! - `trace`：一次运行的身份与事件编号，以及它的事件去往哪里：先到运行的读取方，再到观察它们的钩子
//! - `run_scope`：一次运行跨各次尝试所用的内容（循环与 `compactor` 经由它工作）、运行怎样开启，
//!   以及何时摘要它的上下文
//! - `failure`：provider 失败之后怎么做：重试，或从模型以过长为由拒绝的上下文中恢复一次
//! - `interrupted`：为中断的运行留下的未完成工具调用补上结果
//! - `final_answer`：回答，由续写被截断回答的各部分拼接而成
//! - `tests`，只在测试时编译：无法写入的会话怎样在运行行动之前停止它

mod accounting;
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

pub(crate) use self::accounting::{Exhausted, RunAccounting};
use self::final_answer::{final_answer, is_truncated};
use self::run_scope::PERSIST_FAILED;
use self::run_scope::{CompactionPause, RunScope, RunStop};
pub(crate) use self::step_loop::{FirstInput, Halt, LoopConfig, StepLoop};
pub(crate) use self::trace::{EventTarget, RunTrace};
use crate::ai::{Provider, Reasoning};
use crate::compaction::{self, Initiative};
use crate::events::{Event, EventKind, RunOutcome, RunReport};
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
    config: LoopConfig,
    transcript: Transcript,
    /// 与会话的句柄共享，句柄回答在这里等待的请求。
    approvals: Arc<ApprovalGate>,
    pause: CompactionPause,
}

impl Runner {
    /// 创建运行器。运行的每一步在生效之前都记录到 `transcript` 中；它的事件随后发出。
    pub(crate) fn new(config: LoopConfig, transcript: Transcript) -> Self {
        Self {
            config,
            transcript,
            approvals: Arc::default(),
            pause: CompactionPause::default(),
        }
    }

    /// 不执行任务或工具，只摘要旧的前缀，作为 `link` 指定的运行。取消与丢弃 future 只取消这个操作。
    pub(crate) async fn compact(&mut self, link: &RunLink) -> compaction::Report {
        // 范围按 `run` 的方式构建。各自保留自己的副本：目标借用追踪，追踪必须比范围活得久，
        // 而 `run` 还会把运行器的其他字段借给运行。
        let child = link.cancel.child_token();
        let _cancel_on_drop = child.drop_guard_ref();
        let trace = self.config.trace(&self.transcript, link.id.clone(), child.clone());
        let target = EventTarget {
            sender: &link.sender,
            trace: &trace,
            hooks: &self.config.hooks,
        };
        let run_start = self.transcript.entries().len();
        let mut scope = RunScope {
            transcript: &mut self.transcript,
            run_start,
            target,
            config: &self.config,
            pause: &mut self.pause,
        };
        scope.compact(Initiative::Manual, 1).await.into()
    }

    /// 循环的配置。
    pub(crate) fn config(&self) -> &LoopConfig {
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

    /// 会话，供宿主在运行之间对它操作：切换分支，或写入它自己的记录（例如扩展的状态）。
    pub(crate) fn transcript_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }

    /// 从 `start` 运行到结束，作为 `link` 指定的运行：一条提示，或会话现在的样子（此时回答什么，
    /// 见 [`Session::continue_run`](crate::session::Session::continue_run)）。
    /// provider 或工具失败时从不 panic；报告说明运行怎样结束。
    pub(crate) async fn run(&mut self, start: Start, link: &RunLink) -> RunReport {
        let run_cancel = link.cancel.child_token();
        // 丢弃这个 future 必须取消后台的 provider，即使会话让运行的取消令牌继续存活。
        let _cancel_on_drop = run_cancel.drop_guard_ref();
        let timer = RunTimer::start(self.config.limits.timeout, &run_cancel);
        let Self {
            config,
            transcript,
            approvals,
            pause,
        } = self;
        let trace = config.trace(transcript, link.id.clone(), run_cancel.clone());
        let target = EventTarget {
            sender: &link.sender,
            trace: &trace,
            hooks: &config.hooks,
        };
        // 运行的回答是它在会话现有条目之后添加的内容。按条目计数：即使钩子省略了更早运行的消息，
        // 条目的 ID 也保持稳定。
        let run_start = transcript.entries().len();
        let running = Running {
            scope: RunScope {
                transcript,
                run_start,
                target,
                config,
                pause,
            },
            approvals,
            accounting: RunAccounting::new(&config.limits),
            overflow_recovered: false,
            timer,
        };
        running.run(start).await
    }
}

/// 进行中的一次运行：它记录所经由的范围、它从运行器借来的其他东西，
/// 以及它的各次尝试到目前为止的花费。
struct Running<'a> {
    scope: RunScope<'a>,
    approvals: &'a ApprovalGate,
    accounting: RunAccounting,
    /// 已经从上下文溢出中恢复过一次。
    overflow_recovered: bool,
    timer: RunTimer,
}

impl Running<'_> {
    /// 从 `start` 开启运行，运行它的各次尝试，并报告它怎样结束。
    async fn run(mut self, start: Start) -> RunReport {
        let stop = match self.scope.open(start).await {
            Ok(first) => self.attempts(first).await,
            Err(error) => RunStop::Failed(error),
        };
        self.close(stop).await
    }

    /// 进行一次以 `first` 开始的尝试，然后只要预算与重试策略允许，就重试或从上下文溢出中恢复，
    /// 直到某次尝试结束运行。第一次之后的尝试以对话现在的样子开始。
    async fn attempts(&mut self, mut first: FirstInput) -> RunStop {
        loop {
            let steps_before = self.accounting.task_steps;
            let (failed, failed_id) = match self
                .attempt(std::mem::replace(&mut first, FirstInput::Conversation))
                .await
            {
                Halt::Ended(ending) => break RunStop::Ended(ending),
                // 钩子与记录的失败不同于失败的 provider 响应，不会重试。
                Halt::Failed(error) => break RunStop::Failed(error),
                Halt::Unrecorded(error) => break RunStop::Failed(format!("{error:#}")),
                Halt::ProviderFailed { message, entry_id } => (message, entry_id),
            };
            let attempt_steps = self.accounting.task_steps - steps_before;
            if let Err(stop) = self.after_failure(&failed, &failed_id, attempt_steps).await {
                break stop;
            }
        }
    }

    /// 进行一次尝试：运行循环，循环把花费计入运行的账目并检查运行的预算。返回循环停止的原因。
    async fn attempt(&mut self, first: FirstInput) -> Halt {
        self.accounting.attempts = self.accounting.attempts.saturating_add(1);
        // 只为这次尝试再次借用范围，这样循环对范围的借用与范围对运行器的借用一起结束。
        StepLoop::new(self.scope.reborrow(), self.approvals, &mut self.accounting)
            .run(first)
            .await
    }

    /// 关闭运行：保存钩子要求记录的状态，然后报告运行怎样结束以及它添加的回答。
    async fn close(mut self, stop: RunStop) -> RunReport {
        // 钩子在最后几个事件期间要求记录的状态，在报告运行之前保存，
        // 这样之后读取会话的宿主能找到它。记录失败会让运行失败，排在它已有的任何失败之后。
        let stop = match (self.scope.record_pending_entries().await, stop) {
            (Ok(()), stop) => stop,
            (Err(error), RunStop::Failed(reason)) => RunStop::Failed(format!("{reason}; then {error:#}")),
            (Err(error), RunStop::Ended(_)) => RunStop::Failed(format!("{error:#}")),
        };
        let transcript = &self.scope.transcript;
        let added = transcript.messages_since(self.scope.run_start);
        let (outcome, error) = self.conclude(stop, is_truncated(&added));
        let accounting = &self.accounting;
        let report = RunReport {
            outcome,
            final_text: final_answer(&added),
            model_requests: accounting.model_requests,
            retries: accounting.retries,
            usage: accounting.usage.clone(),
            tool_usage: accounting.tool_usage.clone(),
            denied_calls: accounting.denied_calls,
            error,
            session_id: transcript.header().id.clone(),
        };
        self.scope
            .target
            .emit(EventKind::RunEnd {
                report: Box::new(report.clone()),
            })
            .await;
        report
    }

    /// 运行怎样结束，与报告所述一致；`truncated` 说明它的最后一个回答是否在输出 token
    /// 上限处被截断。
    fn conclude(&self, stop: RunStop, truncated: bool) -> (RunOutcome, Option<String>) {
        const TRUNCATED: &str = "the answer was cut off at the output token limit";
        let ending = match stop {
            RunStop::Failed(error) => return (RunOutcome::Failed, Some(error)),
            RunStop::Ended(ending) => ending,
        };
        let error = match ending {
            Ending::Completed => None,
            Ending::Truncated => Some(TRUNCATED.to_string()),
            Ending::BudgetExhausted(exhausted) if truncated => Some(format!("{exhausted}; {TRUNCATED}")),
            Ending::BudgetExhausted(exhausted) => Some(exhausted.to_string()),
            // 时间上限会取消尝试，只有计时器能把这种取消与调用方的取消区分开。
            Ending::Cancelled => match self.timer.reached() {
                Some(limit) => {
                    return (
                        RunOutcome::TimedOut,
                        Some(format!("run exceeded the {limit:?} time limit")),
                    );
                }
                None => Some("run was cancelled".to_string()),
            },
        };
        (ending.outcome(truncated), error)
    }
}

/// 没有失败时，一次尝试（以及随之的运行）怎样结束。失败不在其中：它带着原因（[`Halt::Failed`]、
/// [`RunStop::Failed`]）。时间上限也不在其中：它取消运行，由运行的计时器把它与调用方的取消区分开。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Ending {
    Completed,
    /// 回答在输出 token 上限处被截断。
    Truncated,
    /// 某个预算不再给下一个请求留出余量。
    BudgetExhausted(Exhausted),
    Cancelled,
}

impl Ending {
    /// 事件与报告中的结果名称；`truncated` 说明运行的最后一个回答是否在输出 token 上限处被截断。
    pub(crate) fn outcome(self, truncated: bool) -> RunOutcome {
        match self {
            Self::Completed => RunOutcome::Completed,
            Self::Truncated => RunOutcome::Truncated,
            Self::BudgetExhausted(exhausted) => RunOutcome::BudgetExhausted {
                budget: exhausted.budget(),
                truncated,
            },
            Self::Cancelled => RunOutcome::Cancelled,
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

/// 运行的墙钟时间上限一过就取消运行，并记住这件事。
struct RunTimer {
    limit: Option<Duration>,
    timed_out: Arc<AtomicBool>,
    _task: Option<AbortOnDrop<()>>,
}

impl RunTimer {
    fn start(limit: Option<Duration>, cancel: &CancellationToken) -> Self {
        let timed_out = Arc::new(AtomicBool::new(false));
        let task = limit.map(|limit| {
            let token = cancel.clone();
            let flag = timed_out.clone();
            AbortOnDrop(tokio::spawn(async move {
                tokio::time::sleep(limit).await;
                flag.store(true, Ordering::SeqCst);
                token.cancel();
            }))
        });
        Self {
            limit,
            timed_out,
            _task: task,
        }
    }

    /// 上限已经过去并取消了运行时，返回这个上限。
    fn reached(&self) -> Option<Duration> {
        self.limit.filter(|_| self.timed_out.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests;
