//! 每次运行的 span，由一个任务根据信号构建。

use std::borrow::Cow;
use std::collections::HashMap;
use std::time::SystemTime;

use opentelemetry::trace::{SpanContext, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::trace::SdkTracer;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zx_agent::ai::{StopReason, Usage};
use zx_agent::events::{ApprovalResult, Interruption, RequestKind, RunOutcome};

use super::signal::{Signal, What};

/// 根据信号构建 span，由一个任务持有所有打开的 span。
pub(super) async fn export(mut receiver: mpsc::Receiver<Signal>, mut runs: Runs, stop: CancellationToken) {
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            signal = receiver.recv() => match signal {
                Some(signal) => runs.apply(signal),
                None => break,
            },
        }
    }
    // 停止之前发出的仍然算数。
    while let Ok(signal) = receiver.try_recv() {
        runs.apply(signal);
    }
    runs.end_all(SystemTime::now());
}

/// 每次运行打开的 span，按运行 ID。结束事件因队列满而被丢弃的运行保持打开，
/// 直到它的会话开始下一次运行或手动摘要：会话一次只做一件事，所以到那时它之前的运行都已结束。
/// 导出停止时仍然打开的 span 随之结束。
pub(super) struct Runs {
    tracer: SdkTracer,
    open: HashMap<String, Open>,
}

struct Open {
    /// 运行所属的会话。
    session_id: String,
    run: Option<Context>,
    attempt: Option<Context>,
    step: Option<Context>,
    request: Option<Context>,
    compaction: Option<Context>,
    /// 按调用 ID。
    tools: HashMap<String, Context>,
}

impl Open {
    fn new(session_id: String) -> Self {
        Self {
            session_id,
            run: None,
            attempt: None,
            step: None,
            request: None,
            compaction: None,
            tools: HashMap::new(),
        }
    }

    /// 新 span 或事件所属的最内层 span。
    fn current(&self) -> Option<&Context> {
        self.step.as_ref().or(self.attempt.as_ref()).or(self.run.as_ref())
    }

    /// 工具调用的 span；调用没有 span 时为最内层的打开 span。
    fn for_call(&self, call_id: &str) -> Option<&Context> {
        self.tools.get(call_id).or(self.current())
    }

    /// 结束尝试中打开的东西：工具、请求、摘要与步骤。
    fn end_attempt_parts(&mut self, at: SystemTime) {
        for (_, tool) in self.tools.drain() {
            end(Some(tool), at);
        }
        end(self.request.take(), at);
        end(self.compaction.take(), at);
        end(self.step.take(), at);
    }

    /// 在结束尝试中打开的东西之后结束尝试本身，不带只有其结束事件才能给出的信息。
    fn end_attempt(&mut self, at: SystemTime) {
        self.end_attempt_parts(at);
        end(self.attempt.take(), at);
    }

    /// 结束所有仍然打开的 span，不带只有运行的结束事件才能给出的信息。
    fn end_all(&mut self, at: SystemTime) {
        self.end_attempt(at);
        end(self.run.take(), at);
    }

    fn is_empty(&self) -> bool {
        self.run.is_none()
            && self.attempt.is_none()
            && self.step.is_none()
            && self.request.is_none()
            && self.compaction.is_none()
            && self.tools.is_empty()
    }
}

impl Runs {
    pub(super) fn new(tracer: SdkTracer) -> Self {
        Self {
            tracer,
            open: HashMap::new(),
        }
    }

    /// 把 `signal` 应用到其运行的 span 上。
    pub(super) fn apply(&mut self, signal: Signal) {
        let Signal {
            run_id,
            session_id,
            at,
            what,
        } = signal;
        if !self.open.contains_key(&run_id) {
            self.end_lost_runs(&session_id, at);
        }
        let Self { tracer, open } = self;
        let mut run = OpenRun {
            tracer,
            spans: open
                .entry(run_id.clone())
                .or_insert_with(|| Open::new(session_id.clone())),
            run_id: &run_id,
            at,
        };
        match what {
            What::RunStart {
                model,
                provider,
                parent,
            } => run.run_start(session_id, model, provider, parent),
            What::RunEnd {
                outcome,
                model_requests,
                retries,
                usage,
            } => run.run_end(outcome, model_requests, retries, &usage),
            What::AttemptStart { attempt } => run.attempt_start(attempt),
            What::AttemptEnd { outcome } => run.attempt_end(outcome),
            What::StepStart { step } => run.step_start(step),
            What::StepEnd => run.step_end(),
            What::RequestStart { kind, model, attempt } => run.request_start(kind, model, attempt),
            What::Response { usage, stop } => run.response(&usage, stop),
            What::ToolStart { call_id, tool } => run.tool_start(call_id, tool),
            What::Decision { call_id, decision } => run.decision(&call_id, decision),
            What::ApprovalRequested { call_id } => run.approval_requested(&call_id),
            What::ApprovalResolved {
                call_id,
                result,
                wait_ms,
            } => run.approval_resolved(&call_id, result, wait_ms),
            What::ToolEnd {
                call_id,
                is_error,
                usage,
            } => run.tool_end(&call_id, is_error, usage.as_ref()),
            What::CompactionStart {
                automatic,
                input_bytes,
                parent,
            } => run.compaction_start(automatic, input_bytes, parent),
            What::CompactionEnd { usage, output_bytes } => run.compaction_end(&usage, output_bytes),
            What::CompactionFailed => run.compaction_failed(),
            What::Retry { retry, delay_ms } => run.retry(retry, delay_ms),
            What::Overflow => run.overflow(),
            What::HookFailed { hook, phase } => run.hook_failed(hook, phase),
            What::Recovered { call_id, tool, state } => run.recovered(call_id, tool, state),
        }
        // 手动摘要结束后不留下任何打开的 span；运行结束时也一样。
        if open.get(&run_id).is_some_and(Open::is_empty) {
            open.remove(&run_id);
        }
    }

    /// 在 `session_id` 的另一次运行开始时，结束其之前的运行仍然打开的东西。
    fn end_lost_runs(&mut self, session_id: &str, at: SystemTime) {
        self.open.retain(|_, spans| {
            let lost = spans.session_id == session_id;
            if lost {
                spans.end_all(at);
            }
            !lost
        });
    }

    /// 在导出停止时结束所有仍然打开的 span。
    pub(super) fn end_all(&mut self, at: SystemTime) {
        for (_, mut spans) in self.open.drain() {
            spans.end_all(at);
        }
    }
}

/// 在应用信号期间，一次运行的打开的 span，连同开始 span 的 tracer 与信号的时间。
struct OpenRun<'a> {
    tracer: &'a SdkTracer,
    spans: &'a mut Open,
    run_id: &'a str,
    at: SystemTime,
}

impl OpenRun<'_> {
    fn run_start(&mut self, session_id: String, model: String, provider: String, parent: Option<SpanContext>) {
        let attributes = vec![
            KeyValue::new("zx.run.id", self.run_id.to_string()),
            KeyValue::new("zx.model", model),
            KeyValue::new("zx.provider", provider),
            KeyValue::new("zx.session.id", session_id),
        ];
        self.spans.run = Some(start(self.tracer, "run", self.at, attributes, parent.map(remote)));
    }

    fn run_end(&mut self, outcome: RunOutcome, model_requests: u32, retries: u32, usage: &Usage) {
        self.spans.end_attempt(self.at);
        if let Some(run) = self.spans.run.take() {
            let mut attributes = outcome_attributes(outcome);
            attributes.extend([
                KeyValue::new("zx.model_requests", i64::from(model_requests)),
                KeyValue::new("zx.retries", i64::from(retries)),
            ]);
            attributes.extend(usage_attributes(usage));
            finish(&run, self.at, attributes, outcome == RunOutcome::Failed);
        }
    }

    fn attempt_start(&mut self, attempt: u32) {
        self.spans.end_attempt(self.at);
        let attributes = vec![KeyValue::new("zx.attempt", i64::from(attempt))];
        let parent = self.spans.run.clone();
        self.spans.attempt = Some(start(self.tracer, "attempt", self.at, attributes, parent));
    }

    fn attempt_end(&mut self, outcome: RunOutcome) {
        self.spans.end_attempt_parts(self.at);
        if let Some(attempt) = self.spans.attempt.take() {
            finish(
                &attempt,
                self.at,
                outcome_attributes(outcome),
                outcome == RunOutcome::Failed,
            );
        }
    }

    fn step_start(&mut self, step: u32) {
        end(self.spans.step.take(), self.at);
        let parent = self.spans.attempt.as_ref().or(self.spans.run.as_ref()).cloned();
        let attributes = vec![KeyValue::new("zx.step", i64::from(step))];
        self.spans.step = Some(start(self.tracer, "step", self.at, attributes, parent));
    }

    fn step_end(&mut self) {
        end(self.spans.step.take(), self.at);
    }

    fn request_start(&mut self, kind: RequestKind, model: String, attempt: u32) {
        end(self.spans.request.take(), self.at);
        // 摘要请求属于它的摘要。
        let parent = self.spans.compaction.as_ref().or(self.spans.current()).cloned();
        let attributes = vec![
            KeyValue::new("zx.request.kind", kind.name()),
            KeyValue::new("zx.model", model),
            KeyValue::new("zx.attempt", i64::from(attempt)),
        ];
        self.spans.request = Some(start(self.tracer, "request", self.at, attributes, parent));
    }

    fn response(&mut self, usage: &Usage, stop: StopReason) {
        if let Some(request) = self.spans.request.take() {
            let mut attributes = usage_attributes(usage);
            attributes.push(KeyValue::new("zx.stop_reason", stop.name()));
            finish(&request, self.at, attributes, stop == StopReason::Error);
        }
    }

    fn tool_start(&mut self, call_id: String, tool: String) {
        let name = format!("tool {tool}");
        let attributes = vec![
            KeyValue::new("zx.tool.name", tool),
            KeyValue::new("zx.tool.call_id", call_id.clone()),
        ];
        let context = start(self.tracer, name, self.at, attributes, self.spans.current().cloned());
        self.spans.tools.insert(call_id, context);
    }

    fn decision(&self, call_id: &str, decision: &'static str) {
        let attributes = vec![KeyValue::new("zx.decision", decision)];
        event(self.spans.for_call(call_id), "decision", self.at, attributes);
    }

    fn approval_requested(&self, call_id: &str) {
        event(self.spans.for_call(call_id), "approval_requested", self.at, Vec::new());
    }

    fn approval_resolved(&self, call_id: &str, result: ApprovalResult, wait_ms: u64) {
        let attributes = vec![
            KeyValue::new("zx.approval.result", result.name()),
            KeyValue::new("zx.approval.wait_ms", saturate(wait_ms)),
        ];
        event(self.spans.for_call(call_id), "approval_resolved", self.at, attributes);
    }

    /// 结束调用的 span；`usage` 是工具在自己的工作上的消耗，设在它的 span 上，就像模型的 token
    /// 设在请求上一样。
    fn tool_end(&mut self, call_id: &str, is_error: bool, usage: Option<&Usage>) {
        if let Some(tool) = self.spans.tools.remove(call_id) {
            let mut attributes = vec![KeyValue::new("zx.tool.is_error", is_error)];
            if let Some(usage) = usage {
                attributes.extend(usage_attributes(usage));
            }
            finish(&tool, self.at, attributes, is_error);
        }
    }

    fn compaction_start(&mut self, automatic: bool, input_bytes: usize, parent: Option<SpanContext>) {
        end(self.spans.compaction.take(), self.at);
        let attributes = vec![
            KeyValue::new("zx.compaction.automatic", automatic),
            KeyValue::new("zx.compaction.input_bytes", saturate(input_bytes)),
        ];
        // 手动摘要不属于任何运行，所以开始自己的一条追踪，有调用方 span 时位于其下。
        let parent = self.spans.current().cloned().or_else(|| parent.map(remote));
        self.spans.compaction = Some(start(self.tracer, "compaction", self.at, attributes, parent));
    }

    /// 结束摘要及其请求；摘要的回答在这里报告，而不是作为运行中的消息。
    fn compaction_end(&mut self, usage: &Usage, output_bytes: usize) {
        end(self.spans.request.take(), self.at);
        if let Some(compaction) = self.spans.compaction.take() {
            let mut attributes = usage_attributes(usage);
            attributes.push(KeyValue::new("zx.compaction.output_bytes", saturate(output_bytes)));
            finish(&compaction, self.at, attributes, false);
        }
    }

    fn compaction_failed(&mut self) {
        end(self.spans.request.take(), self.at);
        if let Some(compaction) = self.spans.compaction.take() {
            finish(&compaction, self.at, Vec::new(), true);
        }
    }

    fn retry(&self, retry: u32, delay_ms: u64) {
        let attributes = vec![
            KeyValue::new("zx.retry", i64::from(retry)),
            KeyValue::new("zx.delay_ms", saturate(delay_ms)),
        ];
        event(self.spans.run.as_ref(), "retry_scheduled", self.at, attributes);
    }

    fn overflow(&self) {
        event(self.spans.run.as_ref(), "context_overflow", self.at, Vec::new());
    }

    fn hook_failed(&self, hook: String, phase: &'static str) {
        let attributes = vec![KeyValue::new("zx.hook", hook), KeyValue::new("zx.hook.phase", phase)];
        event(self.spans.current(), "hook_failed", self.at, attributes);
    }

    fn recovered(&self, call_id: String, tool: String, state: Interruption) {
        let attributes = vec![
            KeyValue::new("zx.tool.name", tool),
            KeyValue::new("zx.tool.call_id", call_id),
            KeyValue::new("zx.recovery.state", state.name()),
        ];
        event(self.spans.run.as_ref(), "tool_call_recovered", self.at, attributes);
    }
}

fn start(
    tracer: &SdkTracer,
    name: impl Into<Cow<'static, str>>,
    at: SystemTime,
    attributes: Vec<KeyValue>,
    parent: Option<Context>,
) -> Context {
    let builder = tracer
        .span_builder(name)
        .with_start_time(at)
        .with_attributes(attributes);
    // 空的上下文会产生新的追踪；不查看当前的追踪。
    let parent = parent.unwrap_or_default();
    let span = tracer.build_with_context(builder, &parent);
    parent.with_span(span)
}

/// 在另一个进程的 span 之下开始追踪所用的上下文。
fn remote(parent: SpanContext) -> Context {
    Context::new().with_remote_span_context(parent)
}

/// 有 `span` 时在 `at` 结束它。
fn end(span: Option<Context>, at: SystemTime) {
    if let Some(span) = span {
        finish(&span, at, Vec::new(), false);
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

fn event(span: Option<&Context>, name: &'static str, at: SystemTime, attributes: Vec<KeyValue>) {
    if let Some(span) = span {
        span.span().add_event_with_timestamp(name, at, attributes);
    }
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
