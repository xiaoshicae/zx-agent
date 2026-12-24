//! 事件怎样变成 span：钩子把每个事件直接应用到它的会话打开的 span 上，只取元数据。

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use opentelemetry::trace::{Span, SpanContext, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::trace::SdkTracer;
use zx_ai::{Message, StopReason, Usage};
use zx_core::events::{Event, EventKind, RunOutcome};
use zx_core::hooks::{Hook, HookContext, HookResult};
use zx_util::sync::lock;

/// 把它所注册到的 agent 的运行变成 span。它从不等待、从不失败，所以按顺序看到每个事件，
/// 包括被取消的运行的事件。由 [`Telemetry::hook`](super::Telemetry::hook)
/// 做出；它的副本导出到同一个地方。
#[derive(Clone)]
pub struct TraceHook {
    /// agent 的各个会话同时运行，共用这一个 `&self` 钩子。锁内只改内存中的 span：
    /// 发送由批处理器自己的线程做，它的队列满了就丢弃，从不让运行等待。
    pub(super) spans: Arc<Mutex<Spans>>,
    /// 调用方的 span，运行接续它。
    pub(super) caller: Option<SpanContext>,
}

#[async_trait]
impl Hook for TraceHook {
    async fn on_event(&self, event: &Event, _ctx: &HookContext) -> HookResult<()> {
        lock(&self.spans).apply(event, self.caller.as_ref());
        Ok(())
    }
}

/// 打开的 span，按会话 ID：会话一次只做一件事，即一次运行或一次手动摘要。
pub(super) struct Spans {
    tracer: SdkTracer,
    open: HashMap<String, Open>,
    /// 开始过的 span 数，不含没有被采样的；每个都会结束，最迟在导出停止时（[`Self::end_all`]）。
    pub(super) begun: u64,
}

/// 一次运行或手动摘要打开的 span。
#[derive(Default)]
struct Open {
    run_id: String,
    /// 一个在另一个之内，外层在前。
    nested: Vec<(Level, Context)>,
    /// 执行中的工具调用，按调用 ID；它们并行，都在步骤之内。
    tools: HashMap<String, Context>,
}

/// span 在哪一层，外层在前：一层开始或结束时，这一层与更内层仍然打开的 span 都随之结束。
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Level {
    Run,
    Attempt,
    Step,
    Compaction,
    Request,
}

impl Spans {
    pub(super) fn new(tracer: SdkTracer) -> Self {
        Self {
            tracer,
            open: HashMap::new(),
            begun: 0,
        }
    }

    /// 把 `event` 应用到它的会话打开的 span 上；`caller` 是调用方的 span，追踪在其下开始。
    #[expect(clippy::too_many_lines, reason = "one arm per event variant")]
    pub(super) fn apply(&mut self, event: &Event, caller: Option<&SpanContext>) {
        let at = UNIX_EPOCH + Duration::from_millis(event.at_ms);
        let open = self.open.entry(event.session_id.clone()).or_default();
        // 宿主丢弃了还没结束的 `Run`：没有结束事件，会话开始做下一件事时结束它的 span。
        if open.run_id != event.run_id {
            open.end_all(at);
            open.run_id.clone_from(&event.run_id);
        }
        let mut now = Now {
            tracer: &self.tracer,
            begun: &mut self.begun,
            open,
            at,
            caller,
        };
        match &event.event {
            EventKind::RunStart { model, provider } => {
                let attributes = vec![
                    KeyValue::new("zx.run.id", event.run_id.clone()),
                    KeyValue::new("zx.model", model.clone()),
                    KeyValue::new("zx.provider", provider.clone()),
                    KeyValue::new("zx.session.id", event.session_id.clone()),
                ];
                now.start(Level::Run, "run", attributes);
            }
            EventKind::RunEnd { report } => {
                let mut attributes = outcome_attributes(report.outcome);
                attributes.push(KeyValue::new("zx.model_requests", i64::from(report.model_requests)));
                attributes.push(KeyValue::new("zx.retries", i64::from(report.retries)));
                attributes.extend(usage_attributes(&report.usage));
                now.end(Level::Run, attributes, report.outcome == RunOutcome::Failed);
            }
            EventKind::AttemptStart { attempt } => {
                let attributes = vec![KeyValue::new("zx.attempt", i64::from(*attempt))];
                now.start(Level::Attempt, "attempt", attributes);
            }
            EventKind::AttemptEnd { outcome } => {
                let failed = *outcome == RunOutcome::Failed;
                now.end(Level::Attempt, outcome_attributes(*outcome), failed);
            }
            EventKind::StepStart { step } => {
                now.start(Level::Step, "step", vec![KeyValue::new("zx.step", i64::from(*step))]);
            }
            EventKind::StepEnd { .. } => now.end(Level::Step, Vec::new(), false),
            EventKind::RequestStart {
                kind, model, attempt, ..
            } => {
                let attributes = vec![
                    KeyValue::new("zx.request.kind", kind.name()),
                    KeyValue::new("zx.model", model.clone()),
                    KeyValue::new("zx.attempt", i64::from(*attempt)),
                ];
                now.start(Level::Request, "request", attributes);
            }
            EventKind::MessageEnd {
                message: Message::Assistant(answer),
                ..
            } => {
                let mut attributes = usage_attributes(&answer.usage);
                attributes.push(KeyValue::new("zx.stop_reason", answer.stop_reason.name()));
                now.end(Level::Request, attributes, answer.stop_reason == StopReason::Error);
            }
            EventKind::ToolExecutionStart {
                tool_call_id,
                tool_name,
                ..
            } => now.tool_start(tool_call_id, tool_name),
            EventKind::ToolExecutionEnd {
                tool_call_id,
                is_error,
                usage,
                ..
            } => now.tool_end(tool_call_id, *is_error, usage.as_ref()),
            // 不含理由，因为理由可能引用调用内容。
            EventKind::ToolDecision {
                tool_call_id, decision, ..
            } => {
                let attributes = vec![KeyValue::new("zx.decision", decision.name())];
                now.note(Some(tool_call_id), "decision", attributes);
            }
            EventKind::ApprovalRequested { tool_call_id, .. } => {
                now.note(Some(tool_call_id), "approval_requested", Vec::new());
            }
            EventKind::ApprovalResolved {
                tool_call_id,
                approval,
                wait_ms,
                ..
            } => {
                let attributes = vec![
                    KeyValue::new("zx.approval.result", approval.name()),
                    KeyValue::new("zx.approval.wait_ms", saturate(*wait_ms)),
                ];
                now.note(Some(tool_call_id), "approval_resolved", attributes);
            }
            EventKind::CompactionStart { input_bytes, automatic } => {
                let attributes = vec![
                    KeyValue::new("zx.compaction.automatic", *automatic),
                    KeyValue::new("zx.compaction.input_bytes", saturate(*input_bytes)),
                ];
                now.start(Level::Compaction, "compaction", attributes);
            }
            // 摘要的回答在这里报告，而不是作为运行中的消息。
            EventKind::CompactionEnd {
                usage, output_bytes, ..
            } => {
                let mut attributes = usage_attributes(usage);
                attributes.push(KeyValue::new("zx.compaction.output_bytes", saturate(*output_bytes)));
                now.end(Level::Compaction, attributes, false);
            }
            EventKind::CompactionFailed { .. } => now.end(Level::Compaction, Vec::new(), true),
            EventKind::RetryScheduled { retry, delay_ms, .. } => {
                let attributes = vec![
                    KeyValue::new("zx.retry", i64::from(*retry)),
                    KeyValue::new("zx.delay_ms", saturate(*delay_ms)),
                ];
                now.note(None, "retry_scheduled", attributes);
            }
            // 错误文本可能引用请求，所以只导出出错这一事实。
            EventKind::ContextOverflow { .. } => now.note(None, "context_overflow", Vec::new()),
            EventKind::HookFailed { hook, phase, .. } => {
                let attributes = vec![
                    KeyValue::new("zx.hook", hook.clone()),
                    KeyValue::new("zx.hook.phase", phase.name()),
                ];
                now.note(None, "hook_failed", attributes);
            }
            EventKind::ToolCallRecovered {
                tool_call_id,
                tool_name,
                state,
            } => {
                let attributes = vec![
                    KeyValue::new("zx.tool.name", tool_name.clone()),
                    KeyValue::new("zx.tool.call_id", tool_call_id.clone()),
                    KeyValue::new("zx.recovery.state", state.name()),
                ];
                now.note(None, "tool_call_recovered", attributes);
            }
            // 流式片段、其他消息、上下文修正与扩展记录都是内容，不是 span。
            EventKind::MessageStart { .. }
            | EventKind::MessageUpdate { .. }
            | EventKind::MessageEnd { .. }
            | EventKind::ToolExecutionUpdate { .. }
            | EventKind::ContextEdited { .. }
            | EventKind::CustomEntry { .. } => {}
        }
        if now.open.nested.is_empty() {
            self.open.remove(&event.session_id);
        }
    }

    /// 在导出停止时结束所有仍然打开的 span。
    pub(super) fn end_all(&mut self, at: SystemTime) {
        for (_, mut open) in self.open.drain() {
            open.end_all(at);
        }
    }
}

impl Open {
    /// 结束比 `level` 更内层的 span，取出 `level` 这一层的（打开着时），由调用方结束。
    fn take(&mut self, level: Level, at: SystemTime) -> Option<Context> {
        if level <= Level::Step {
            for (_, tool) in self.tools.drain() {
                finish(&tool, at, Vec::new(), false);
            }
        }
        while let Some((_, inner)) = self.nested.pop_if(|(open, _)| *open > level) {
            finish(&inner, at, Vec::new(), false);
        }
        self.nested.pop_if(|(open, _)| *open == level).map(|(_, span)| span)
    }

    /// 结束所有仍然打开的 span，不带只有它们的结束事件才能给出的信息。
    fn end_all(&mut self, at: SystemTime) {
        if let Some(run) = self.take(Level::Run, at) {
            finish(&run, at, Vec::new(), false);
        }
    }
}

/// 应用一个事件时：它的会话打开的 span，以及它的时间。
struct Now<'a> {
    tracer: &'a SdkTracer,
    begun: &'a mut u64,
    open: &'a mut Open,
    at: SystemTime,
    caller: Option<&'a SpanContext>,
}

impl Now<'_> {
    /// 开始 `level` 层的 span，在最内层仍然打开的 span 之内。
    fn start(&mut self, level: Level, name: &'static str, attributes: Vec<KeyValue>) {
        if let Some(previous) = self.open.take(level, self.at) {
            finish(&previous, self.at, Vec::new(), false);
        }
        let span = self.begin(name.into(), attributes);
        self.open.nested.push((level, span));
    }

    /// 结束 `level` 层的 span（打开着时），带上它要报告的内容。
    fn end(&mut self, level: Level, attributes: Vec<KeyValue>, failed: bool) {
        if let Some(span) = self.open.take(level, self.at) {
            finish(&span, self.at, attributes, failed);
        }
    }

    fn tool_start(&mut self, call_id: &str, tool: &str) {
        let attributes = vec![
            KeyValue::new("zx.tool.name", tool.to_string()),
            KeyValue::new("zx.tool.call_id", call_id.to_string()),
        ];
        let span = self.begin(format!("tool {tool}").into(), attributes);
        self.open.tools.insert(call_id.to_string(), span);
    }

    /// `usage` 是工具在自己的工作上的消耗，设在它的 span 上，就像模型的 token 设在请求上一样。
    fn tool_end(&mut self, call_id: &str, is_error: bool, usage: Option<&Usage>) {
        if let Some(tool) = self.open.tools.remove(call_id) {
            let mut attributes = vec![KeyValue::new("zx.tool.is_error", is_error)];
            attributes.extend(usage.map(usage_attributes).unwrap_or_default());
            finish(&tool, self.at, attributes, is_error);
        }
    }

    /// 把事件 `name` 记在调用 `call_id` 的 span 上；没有这个 span 时记在最内层打开的 span 上。
    fn note(&self, call_id: Option<&str>, name: &'static str, attributes: Vec<KeyValue>) {
        let call = call_id.and_then(|id| self.open.tools.get(id));
        if let Some(span) = call.or(self.innermost()) {
            span.span().add_event_with_timestamp(name, self.at, attributes);
        }
    }

    fn innermost(&self) -> Option<&Context> {
        self.open.nested.last().map(|(_, span)| span)
    }

    /// 在最内层打开的 span 之内开始一个 span；没有打开的时，开始一条追踪，有调用方时在其 span 之下。
    fn begin(&mut self, name: Cow<'static, str>, attributes: Vec<KeyValue>) -> Context {
        let parent = match (self.innermost(), self.caller) {
            (Some(parent), _) => parent.clone(),
            (None, Some(caller)) => Context::new().with_remote_span_context(caller.clone()),
            // 空的上下文会产生新的追踪；不查看当前的追踪。
            (None, None) => Context::new(),
        };
        let builder = self
            .tracer
            .span_builder(name)
            .with_start_time(self.at)
            .with_attributes(attributes);
        let span = self.tracer.build_with_context(builder, &parent);
        *self.begun += u64::from(span.span_context().is_sampled());
        parent.with_span(span)
    }
}

/// 在 `at` 结束 `span`，带上它要报告的内容，`failed` 时标记为错误。每个 span 都在这里结束。
fn finish(span: &Context, at: SystemTime, attributes: Vec<KeyValue>, failed: bool) {
    let span = span.span();
    span.set_attributes(attributes);
    if failed {
        span.set_status(Status::error("error"));
    }
    span.end_with_timestamp(at);
}

fn usage_attributes(usage: &Usage) -> Vec<KeyValue> {
    let mut attributes = vec![
        KeyValue::new("zx.usage.input_tokens", saturate(usage.input)),
        KeyValue::new("zx.usage.output_tokens", saturate(usage.output)),
        KeyValue::new("zx.usage.cache_read_tokens", saturate(usage.cache_read)),
    ];
    if usage.cache_write > 0 {
        attributes.push(KeyValue::new(
            "zx.usage.cache_write_tokens",
            saturate(usage.cache_write),
        ));
    }
    if usage.reasoning > 0 {
        attributes.push(KeyValue::new("zx.usage.reasoning_tokens", saturate(usage.reasoning)));
    }
    if let Some(cost) = usage.total_cost {
        attributes.push(KeyValue::new("zx.usage.total_cost", cost));
    }
    attributes
}

/// 运行或尝试怎样结束：它的结果；预算用完时，是哪项预算，以及最后的回答是否被截断。
fn outcome_attributes(outcome: RunOutcome) -> Vec<KeyValue> {
    let mut attributes = vec![KeyValue::new("zx.outcome", outcome.name())];
    if let RunOutcome::BudgetExhausted { budget, truncated } = outcome {
        attributes.push(KeyValue::new("zx.budget", budget.name()));
        attributes.push(KeyValue::new("zx.truncated", truncated));
    }
    attributes
}

/// 属性中的整数是有符号的；超出范围的计数显示为最大值。
fn saturate(value: impl TryInto<i64>) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests;
