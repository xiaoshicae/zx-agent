//! 作为信号的事件：导出任务从每个事件中需要的内容，只有元数据，由钩子经有界队列交出，
//! 运行从不等待这个队列。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use opentelemetry::trace::SpanContext;
use tokio::sync::mpsc;
use zx_agent::ai::{Message, StopReason, Usage};
use zx_agent::events::{ApprovalResult, Event, EventKind, Interruption, RequestKind, RunOutcome};
use zx_agent::hooks::{Hook, HookContext, HookResult};

/// 观察它所注册到的 agent 的运行，把 span 需要的事件传给导出任务。它从不等待、从不失败，
/// 所以按顺序看到每个事件，包括被取消的运行的事件。由 [`Telemetry::hook`](super::Telemetry::hook)
/// 做出；它的副本导出到同一个地方。
#[derive(Clone)]
pub struct TraceHook {
    pub(super) sender: mpsc::Sender<Signal>,
    pub(super) dropped: Arc<AtomicU64>,
    /// 调用方的 span，运行接续它。
    pub(super) parent: Option<SpanContext>,
}

impl TraceHook {
    fn observe(&self, event: &Event) {
        let Some(signal) = Signal::of(event, self.parent.as_ref()) else {
            return;
        };
        if self.sender.try_send(signal).is_err() {
            // 队列已满，或导出已停止：运行从不等待遥测。
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[async_trait]
impl Hook for TraceHook {
    async fn on_event(&self, event: &Event, _ctx: &HookContext) -> HookResult<()> {
        self.observe(event);
        Ok(())
    }
}

/// span 从一个事件中需要的内容：只有元数据。
pub(super) struct Signal {
    pub(super) run_id: String,
    pub(super) session_id: String,
    pub(super) at: SystemTime,
    pub(super) what: What,
}

pub(super) enum What {
    RunStart {
        model: String,
        provider: String,
        /// 在其下开始追踪的调用方 span：只有追踪的第一个 span 的父 span 在追踪之外。
        parent: Option<SpanContext>,
    },
    RunEnd {
        outcome: RunOutcome,
        model_requests: u32,
        retries: u32,
        usage: Usage,
    },
    AttemptStart {
        attempt: u32,
    },
    AttemptEnd {
        outcome: RunOutcome,
    },
    StepStart {
        step: u32,
    },
    StepEnd,
    RequestStart {
        kind: RequestKind,
        model: String,
        attempt: u32,
    },
    Response {
        usage: Usage,
        stop: StopReason,
    },
    ToolStart {
        call_id: String,
        tool: String,
    },
    Decision {
        call_id: String,
        /// 策略的结论，不含理由，因为理由可能引用调用内容。
        decision: &'static str,
    },
    ApprovalRequested {
        call_id: String,
    },
    ApprovalResolved {
        call_id: String,
        result: ApprovalResult,
        wait_ms: u64,
    },
    ToolEnd {
        call_id: String,
        is_error: bool,
        /// 工具在自己的工作上的消耗（如果它报告了）。
        usage: Option<Usage>,
    },
    CompactionStart {
        automatic: bool,
        input_bytes: usize,
        /// 调用方的 span，用于手动摘要：手动摘要不属于任何运行，所以开始自己的一条追踪。
        parent: Option<SpanContext>,
    },
    CompactionEnd {
        usage: Usage,
        output_bytes: usize,
    },
    CompactionFailed,
    Retry {
        retry: u32,
        delay_ms: u64,
    },
    Overflow,
    HookFailed {
        hook: String,
        phase: &'static str,
    },
    Recovered {
        call_id: String,
        tool: String,
        state: Interruption,
    },
}

impl Signal {
    #[expect(clippy::too_many_lines, reason = "one arm per event variant")]
    pub(super) fn of(event: &Event, parent: Option<&SpanContext>) -> Option<Self> {
        let what = match &event.event {
            EventKind::RunStart { model, provider } => What::RunStart {
                model: model.clone(),
                provider: provider.clone(),
                parent: parent.cloned(),
            },
            EventKind::RunEnd { report } => What::RunEnd {
                outcome: report.outcome,
                model_requests: report.model_requests,
                retries: report.retries,
                usage: report.usage.clone(),
            },
            EventKind::AttemptStart { attempt } => What::AttemptStart { attempt: *attempt },
            EventKind::AttemptEnd { outcome } => What::AttemptEnd { outcome: *outcome },
            EventKind::StepStart { step } => What::StepStart { step: *step },
            EventKind::StepEnd { .. } => What::StepEnd,
            EventKind::RequestStart {
                kind, model, attempt, ..
            } => What::RequestStart {
                kind: *kind,
                model: model.clone(),
                attempt: *attempt,
            },
            EventKind::MessageEnd {
                message: Message::Assistant(message),
                ..
            } => What::Response {
                usage: message.usage.clone(),
                stop: message.stop_reason,
            },
            EventKind::ToolExecutionStart {
                tool_call_id,
                tool_name,
                ..
            } => What::ToolStart {
                call_id: tool_call_id.clone(),
                tool: tool_name.clone(),
            },
            EventKind::ToolDecision {
                tool_call_id, decision, ..
            } => What::Decision {
                call_id: tool_call_id.clone(),
                decision: decision.name(),
            },
            EventKind::ApprovalRequested { tool_call_id, .. } => What::ApprovalRequested {
                call_id: tool_call_id.clone(),
            },
            EventKind::ApprovalResolved {
                tool_call_id,
                approval,
                wait_ms,
                ..
            } => What::ApprovalResolved {
                call_id: tool_call_id.clone(),
                result: *approval,
                wait_ms: *wait_ms,
            },
            EventKind::ToolExecutionEnd {
                tool_call_id,
                is_error,
                usage,
                ..
            } => What::ToolEnd {
                call_id: tool_call_id.clone(),
                is_error: *is_error,
                usage: usage.clone(),
            },
            EventKind::CompactionStart { input_bytes, automatic } => What::CompactionStart {
                automatic: *automatic,
                input_bytes: *input_bytes,
                parent: parent.cloned(),
            },
            EventKind::CompactionEnd {
                usage, output_bytes, ..
            } => What::CompactionEnd {
                usage: usage.clone(),
                output_bytes: *output_bytes,
            },
            EventKind::CompactionFailed { .. } => What::CompactionFailed,
            EventKind::RetryScheduled { retry, delay_ms, .. } => What::Retry {
                retry: *retry,
                delay_ms: *delay_ms,
            },
            // 错误文本可能引用请求，所以只导出出错这一事实。
            EventKind::ContextOverflow { .. } => What::Overflow,
            EventKind::HookFailed { hook, phase, .. } => What::HookFailed {
                hook: hook.clone(),
                phase: phase.name(),
            },
            EventKind::ToolCallRecovered {
                tool_call_id,
                tool_name,
                state,
            } => What::Recovered {
                call_id: tool_call_id.clone(),
                tool: tool_name.clone(),
                state: *state,
            },
            // 流式片段、其他消息、上下文修正与扩展记录都是内容，不是 span。
            EventKind::MessageStart { .. }
            | EventKind::MessageUpdate { .. }
            | EventKind::MessageEnd { .. }
            | EventKind::ToolExecutionUpdate { .. }
            | EventKind::ContextEdited { .. }
            | EventKind::CustomEntry { .. } => return None,
        };
        Some(Self {
            run_id: event.run_id.clone(),
            session_id: event.session_id.clone(),
            at: UNIX_EPOCH + Duration::from_millis(event.at_ms),
            what,
        })
    }
}

#[cfg(test)]
mod tests {
    use zx_agent::ai::Role;

    use super::*;
    use crate::otel::test_support::event;

    #[test]
    fn the_hook_drops_events_beyond_its_queue_and_counts_them() {
        let (sender, _receiver) = mpsc::channel(1);
        let hook = TraceHook {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
            parent: None,
        };
        hook.observe(&event(1, EventKind::StepStart { step: 1 }));
        hook.observe(&event(2, EventKind::StepStart { step: 2 }));
        // 与 span 无关：既不入队也不计数。
        hook.observe(&event(3, EventKind::MessageStart { role: Role::Assistant }));
        assert_eq!(hook.dropped.load(Ordering::Relaxed), 1);
    }
}
