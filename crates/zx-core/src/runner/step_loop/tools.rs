//! 工具的校验、审批、执行与结果记录。

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Display;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use futures::FutureExt;
use futures::future::join_all;
use serde_json::Value;

use super::{Halt, StepLoop};
use crate::ai::{Message, ToolCall, ToolResultMessage};
use crate::events::{ApprovalResult, EventKind};
use crate::policy::{ApprovalDecision, ApprovalEnd, ApprovalMode, NO_HUMAN, PolicyDecision, new_approval_id};
use crate::time::{duration_ms, now_ms};
use crate::tools::{Effects, ExecutionMode, MAX_DETAILS_BYTES, MAX_QUEUED_PROGRESS, Tool, ToolContext, ToolOutput};

impl StepLoop<'_, '_> {
    /// 模型称为 `name` 的工具，以及它声明自己会改变什么。
    fn find_tool(&self, name: &str) -> Option<(Arc<dyn Tool>, Effects)> {
        let declared = self.scope.config.tools.declared(name)?;
        Some((Arc::clone(&declared.tool), declared.effects))
    }

    /// 解析 `call` 并检查它的参数，然后运行策略，需要时请求审批。
    /// 被阻止的调用改为携带模型看到的结果。
    async fn check<'c>(&mut self, call: &'c ToolCall) -> Checked<'c> {
        // 先解析与校验，再运行策略或询问宿主。
        let Some((tool, effects)) = self.find_tool(&call.name) else {
            return Checked::blocked(not_executed(format_args!(
                "there is no tool {:?}. Call one of the tools offered.",
                call.name
            )));
        };
        if !self.scope.config.active_tools.is_active(&call.name) {
            return Checked::blocked(not_executed(format_args!(
                "the tool {:?} is not active now. Call one of the tools offered.",
                call.name
            )));
        }
        if let Some(error) = &call.arguments_error {
            return Checked::blocked(invalid_arguments(call, error));
        }
        let prepared = match std::panic::catch_unwind(AssertUnwindSafe(|| tool.prepare_arguments(&call.arguments))) {
            Ok(None) => Cow::Borrowed(call),
            Ok(Some(arguments)) => Cow::Owned(ToolCall {
                arguments,
                ..call.clone()
            }),
            Err(_) => {
                return Checked::blocked(not_executed(format_args!(
                    "preparing the arguments of {:?} panicked.",
                    call.name
                )));
            }
        };
        if let Err(text) = self.validate_arguments(tool.as_ref(), &prepared) {
            return Checked::blocked(text);
        }
        let authorized = self.authorize(&prepared).await;
        // 策略运行期间或调用等待审批期间被取消：不论它们的回答如何，调用都不开始，也没有人拒绝它。
        if self.scope.is_cancelled() {
            return Checked::Ended(CallEnd::not_started());
        }
        if let Err(text) = authorized {
            self.scope.accounting.denied_calls = self.scope.accounting.denied_calls.saturating_add(1);
            return Checked::blocked(text);
        }
        Checked::Ready(Runnable {
            tool,
            effects,
            call: prepared,
        })
    }

    /// 把 `call` 作为一个回答的下一个调用来检查，这个回答到目前为止的调用 ID 为 `seen`。
    /// ID 重复的调用不经检查就被阻止：它的开始记录与结果无法与第一个调用的区分开。
    /// 被取消的运行不开始任何调用，也不就调用询问任何工具、策略或人。
    async fn check_next<'c>(&mut self, call: &'c ToolCall, seen: &mut HashSet<&'c str>) -> Checked<'c> {
        if self.scope.is_cancelled() {
            return Checked::Ended(CallEnd::not_started());
        }
        if seen.insert(&call.id) {
            return self.check(call).await;
        }
        Checked::blocked(not_executed(format_args!(
            "an earlier call of this answer has the ID {:?} too. Give every call an ID of its own.",
            call.id
        )))
    }

    /// 检查 `call` 运行时用的参数：一个符合工具声明的 schema、并通过工具自己校验的 JSON 对象。
    /// 错误是被阻止结果的文本。
    fn validate_arguments(&self, tool: &dyn Tool, call: &ToolCall) -> Result<(), String> {
        if !call.arguments.is_object() {
            return Err(invalid_arguments(call, "expected a JSON object"));
        }
        if let Some(mismatch) = self.scope.config.tools.schema_mismatch(&call.name, &call.arguments) {
            return Err(invalid_arguments(call, mismatch));
        }
        match std::panic::catch_unwind(AssertUnwindSafe(|| tool.validate_arguments(&call.arguments))) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(invalid_arguments(call, error)),
            Err(_) => Err(not_executed(format_args!(
                "checking the arguments of {:?} panicked.",
                call.name
            ))),
        }
    }

    /// 对 `call` 运行策略，策略要求时再请求宿主审批。错误是不能运行的调用的结果文本。
    async fn authorize(&mut self, call: &ToolCall) -> Result<(), String> {
        let decision = self
            .scope
            .config
            .policies
            .check(call, self.scope.trace.policy_context())
            .await;
        self.report_decision(call, decision.clone()).await;
        match decision {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny(reason) => return Err(blocked_by_policy(&reason)),
            PolicyDecision::Ask(reason) => {
                if self.scope.approvals.allows(call) {
                    // 会话级授权涵盖了这个调用：没有询问任何人。
                    self.emit(EventKind::ApprovalResolved {
                        approval_id: None,
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        approval: ApprovalResult::Remembered,
                        reason: None,
                        wait_ms: 0,
                    })
                    .await;
                } else if let Err(denied) = self.ask(call, reason).await {
                    return Err(not_executed(format_args!("approval denied: {denied}")));
                }
            }
        }
        Ok(())
    }

    /// 请求宿主审批 `call`：发布请求，然后在关口等它的回答。没有人可问时，请求立即被拒绝，
    /// 从不在关口等待，所以不会有回答到达。返回调用为什么不能运行。
    async fn ask(&mut self, call: &ToolCall, reason: String) -> Result<(), String> {
        let waiting = match self.scope.config.approval_mode {
            ApprovalMode::Deny => None,
            ApprovalMode::Wait(timeout) => Some((self.scope.approvals.open(), timeout)),
        };
        let approval_id = waiting
            .as_ref()
            .map_or_else(new_approval_id, |(request, _)| request.id().to_string());
        self.emit(EventKind::ApprovalRequested {
            approval_id: approval_id.clone(),
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            args: call.arguments.clone(),
            reason,
        })
        .await;
        let asked = Instant::now();
        let answer = match waiting {
            None => ApprovalEnd::Decided(ApprovalDecision::Deny(NO_HUMAN.into())),
            // 在这个 select 分支结束时撤回，早于报告：之后到来的回答找不到请求。
            Some((mut request, timeout)) => request.wait(timeout, self.scope.cancel()).await,
        };
        let (approval, denial) = match answer {
            ApprovalEnd::Decided(ApprovalDecision::AllowOnce) => (ApprovalResult::AllowOnce, None),
            ApprovalEnd::Decided(ApprovalDecision::AllowSession) => {
                self.scope.approvals.remember(call);
                (ApprovalResult::AllowSession, None)
            }
            ApprovalEnd::Decided(ApprovalDecision::Deny(reason)) => (ApprovalResult::Denied, Some(reason)),
            ApprovalEnd::TimedOut(timeout) => (
                ApprovalResult::TimedOut,
                Some(format!("nobody answered the approval request within {timeout:?}")),
            ),
            ApprovalEnd::Cancelled => (
                ApprovalResult::Cancelled,
                Some("the run was cancelled while the call waited for approval".to_string()),
            ),
        };
        self.emit(EventKind::ApprovalResolved {
            approval_id: Some(approval_id),
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            approval,
            reason: denial.clone(),
            wait_ms: duration_ms(asked.elapsed()),
        })
        .await;
        denial.map_or(Ok(()), Err)
    }

    /// 报告策略对 `call` 的决定。
    async fn report_decision(&self, call: &ToolCall, decision: PolicyDecision) {
        self.emit(EventKind::ToolDecision {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            decision,
        })
        .await;
    }

    /// 检查、运行并记录一次响应的调用。每个调用都在运行之前记录开始，两种顺序以不同方式保证这一点：
    /// 串行时，每个调用在检查下一个之前完成检查、开始与运行；并行时，所有调用（包括审批）
    /// 都检查完之后才记录任何开始，这样在某个调用等待审批时崩溃，不会给从未运行的调用留下开始记录。
    /// 每个调用都在这里得到结果，被取消的运行也一样：没轮到的调用记录为未开始，
    /// 这样只有死掉的运行才会留下需要下一次运行回答的调用。返回是否每个调用都要求结束尝试；
    /// `calls` 不为空。
    pub(super) async fn execute_tools(&mut self, calls: &[&ToolCall]) -> Result<bool, Halt> {
        let sequential = calls.iter().any(|call| {
            self.scope
                .config
                .tools
                .declared(&call.name)
                .is_some_and(|declared| declared.execution_mode == ExecutionMode::Sequential)
        });
        if sequential {
            self.sequential(calls).await
        } else {
            self.parallel(calls).await
        }
    }

    async fn sequential(&mut self, calls: &[&ToolCall]) -> Result<bool, Halt> {
        let mut all_terminate = true;
        let mut seen = HashSet::new();
        for &call in calls {
            self.tool_start(call).await;
            let checked = self.check_next(call, &mut seen).await;
            if let Checked::Ready(runnable) = &checked {
                self.record_start(runnable).await?;
            }
            let outcome = self.execute_checked(call, checked).await;
            all_terminate &= self.record_result(call, outcome).await?;
        }
        Ok(all_terminate)
    }

    async fn parallel(&mut self, calls: &[&ToolCall]) -> Result<bool, Halt> {
        // 阶段 1：按顺序检查每个调用。审批会可变借用循环，所以都在这里、在任何调用运行之前处理完。
        let mut slots = Vec::new();
        let mut seen = HashSet::new();
        for &call in calls {
            self.tool_start(call).await;
            let checked = self.check_next(call, &mut seen).await;
            slots.push((call, checked));
        }
        // 在任何调用运行之前按调用顺序记录开始，
        // 这样崩溃之后的恢复能区分开始过的调用与从未开始的调用。
        // 在检查期间被取消的运行一个都不开始。
        if !self.scope.is_cancelled() {
            for (_, checked) in &slots {
                if let Checked::Ready(runnable) = checked {
                    self.record_start(runnable).await?;
                }
            }
        }
        // 阶段 2：调用在对循环的同一个共享借用上并发运行；这些 future 既不需要 spawn，
        // 也不需要共享的可变状态。
        let this = &*self;
        let outcomes = join_all(
            slots
                .into_iter()
                .map(|(call, checked)| async move { (call, this.execute_checked(call, checked).await) }),
        )
        .await;
        // 阶段 3：按模型给出的调用顺序记录结果，不论完成顺序。
        let mut all_terminate = true;
        for (call, outcome) in outcomes {
            all_terminate &= self.record_result(call, outcome).await?;
        }
        Ok(all_terminate)
    }

    /// 记录一个有副作用调用的开始；返回错误表示它不能运行。只读调用不记录。
    async fn record_start(&mut self, runnable: &Runnable<'_>) -> Result<(), Halt> {
        let call = &runnable.call;
        match runnable.effects {
            Effects::SideEffects => self
                .scope
                .transcript
                .append_tool_call_started(&call.id, &call.name)
                .await
                .map(|_| ())
                .with_context(|| format!("cannot persist the start of tool call {:?}", call.id))
                .map_err(Halt::Unrecorded),
            Effects::ReadOnly => Ok(()),
        }
    }

    /// 运行一个已检查的调用，或取得不运行的调用的结果，然后让结果经过输出钩子，并报告调用结束。
    /// 钩子看到的是调用运行时的样子，带着 `Tool::prepare_arguments` 改写过的参数；
    /// 运行的取消使调用没能开始或被中断时，内核对它的说明绕过这些钩子。
    async fn execute_checked<'c>(&self, call: &'c ToolCall, checked: Checked<'c>) -> CallOutput {
        let (prepared, ended) = match checked {
            Checked::Ended(ended) => (Cow::Borrowed(call), ended),
            Checked::Ready(Runnable {
                tool,
                effects,
                call: prepared,
            }) => {
                let ended = self.execute(tool.as_ref(), effects, &prepared).await;
                (prepared, ended)
            }
        };
        let outcome = match ended {
            CallEnd::Output(outcome) => self.apply_output_hooks(&prepared, outcome).await,
            CallEnd::Cancelled(outcome) => outcome,
        };
        self.tool_end(call, &outcome).await;
        outcome
    }

    /// 对 `call` 运行 `tool`（它声明自己有 `effects`），直到完成或运行被取消，途中报告进度。
    /// 工具的失败或 panic 变成错误结果。
    async fn execute(&self, tool: &dyn Tool, effects: Effects, call: &ToolCall) -> CallEnd {
        let cancel = self.scope.cancel();
        if cancel.is_cancelled() {
            return CallEnd::not_started();
        }
        let (progress, mut updates) = tokio::sync::mpsc::channel(MAX_QUEUED_PROGRESS);
        let ctx = ToolContext {
            cwd: self.scope.config.cwd.clone(),
            // 这个调用自己的取消令牌：随运行一起取消，而工具为停止自己的工作取消它时，
            // 不会停止运行。
            cancel: cancel.child_token(),
            tool_call_id: Some(call.id.clone()),
            progress: Some(progress),
        };
        let started = Instant::now();
        let future = AssertUnwindSafe(tool.execute(call.arguments.clone(), &ctx)).catch_unwind();
        tokio::pin!(future);
        let result = loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return CallEnd::Cancelled(CallOutput {
                        output: ToolOutput::error(interrupted(effects)),
                        duration_ms: Some(duration_ms(started.elapsed())),
                    });
                }
                update = updates.recv() => {
                    if let Some(update) = update {
                        self.emit_progress(call, update).await;
                    }
                }
                result = &mut future => break result,
            }
        };
        updates.close();
        while let Ok(update) = updates.try_recv() {
            self.emit_progress(call, update).await;
        }
        let output = match result {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => ToolOutput::error(error),
            Err(_) => ToolOutput::error(format!("Failed: the tool {:?} panicked.", tool.name())),
        };
        CallEnd::Output(CallOutput {
            output,
            duration_ms: Some(duration_ms(started.elapsed())),
        })
    }

    /// 让 `call` 的一条进度更新经过脱敏钩子，然后报告它。
    async fn emit_progress(&self, call: &ToolCall, text: String) {
        match self
            .scope
            .config
            .hooks
            .filter_tool_progress(call, ToolOutput::ok(text), self.scope.trace.hook_context())
            .await
        {
            Ok(output) => {
                self.emit(EventKind::ToolExecutionUpdate {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    content: output.content,
                })
                .await;
            }
            Err(error) => {
                // 扣下这条更新；报告的是失败，而不是更新的文本。
                self.report_hook_failure(error).await;
            }
        }
    }

    /// 记录 `call` 的结果，然后报告它并计入工具的花费。返回工具是否要求结束尝试。
    async fn record_result(&mut self, call: &ToolCall, outcome: CallOutput) -> Result<bool, Halt> {
        let terminate = outcome.output.terminate;
        let usage = outcome.output.usage.clone();
        self.append(Message::ToolResult(to_result(call, outcome))).await?;
        if let Some(usage) = &usage {
            self.scope.accounting.count_tool_usage(&call.name, usage);
        }
        Ok(terminate)
    }

    async fn apply_output_hooks(&self, call: &ToolCall, outcome: CallOutput) -> CallOutput {
        let mut output = match self
            .scope
            .config
            .hooks
            .after_tool(call, outcome.output, self.scope.trace.hook_context())
            .await
        {
            Ok(output) => output,
            // 任何失败（包括取消）都丢弃原始输出。
            Err(error) => {
                let failure = self.report_hook_failure(error).await;
                ToolOutput::error(format!(
                    "Withheld: the call ran, but its output did not pass the hooks: {failure}"
                ))
            }
        };
        // 在所有钩子之后在这里截断，这样事件与记录携带相同的内容。
        output.details = output.details.filter(details_fit);
        CallOutput {
            output,
            duration_ms: outcome.duration_ms,
        }
    }

    /// 不运行地回答一个在输出 token 上限处被截断的响应中的每个调用：它们的参数也可能被截断了。
    /// 这些调用从未运行，所以无论输出钩子在它们的结果上设置了什么，它们都不能结束尝试。
    pub(super) async fn reject_truncated_tools(&mut self, calls: &[&ToolCall]) -> Result<(), Halt> {
        for &call in calls {
            self.tool_start(call).await;
            let blocked = Checked::blocked(not_executed(
                "the answer reached the output token limit, so its arguments may be cut short. Call the tool again with complete arguments.",
            ));
            let outcome = self.execute_checked(call, blocked).await;
            self.record_result(call, outcome).await?;
        }
        Ok(())
    }

    async fn tool_start(&self, call: &ToolCall) {
        self.emit(EventKind::ToolExecutionStart {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            args: call.arguments.clone(),
        })
        .await;
    }

    async fn tool_end(&self, call: &ToolCall, outcome: &CallOutput) {
        self.emit(EventKind::ToolExecutionEnd {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            is_error: outcome.output.is_error,
            duration_ms: outcome.duration_ms,
            details: outcome.output.details.clone(),
            usage: outcome.output.usage.clone(),
        })
        .await;
    }
}

/// 一个调用产出了什么，在它成为结果消息之前。
struct CallOutput {
    output: ToolOutput,
    duration_ms: Option<u64>,
}

impl CallOutput {
    fn blocked(text: impl Into<String>) -> Self {
        Self {
            output: ToolOutput::error(text),
            duration_ms: None,
        }
    }
}

/// 没有运行的调用的结果文本，以及原因。内核写的结果开头说明调用的下场：没有执行、被中断、失败了，
/// 或者输出被扣下。
fn not_executed(why: impl Display) -> String {
    format!("Not executed: {why}")
}

/// 参数对其工具无效的调用的结果文本。
fn invalid_arguments(call: &ToolCall, reason: impl Display) -> String {
    not_executed(format_args!("the arguments of {:?} are invalid: {reason}", call.name))
}

/// 被策略拒绝的调用的结果文本。
fn blocked_by_policy(reason: &str) -> String {
    not_executed(format_args!("a policy denied it: {reason}"))
}

/// 一个调用的结局，在输出钩子之前。
enum CallEnd {
    /// 工具的结果，或被阻止调用的结果：输出钩子会看到它，失败的钩子会扣下它。
    Output(CallOutput),
    /// 运行在调用开始之前或运行期间被取消。结果是内核自己的说明，其中没有工具的内容需要扣下，
    /// 也没有钩子看到它：被取消的运行不等待任何钩子。
    Cancelled(CallOutput),
}

impl CallEnd {
    /// 因运行先被取消而从未开始的调用的结束。
    fn not_started() -> Self {
        Self::Cancelled(CallOutput::blocked(not_executed(CANCELLED_FIRST)))
    }
}

/// 经过检查的调用。
enum Checked<'c> {
    /// 调用不运行：被某项检查阻止，或运行的取消使它没能开始。这就是它的结束方式。
    Ended(CallEnd),
    Ready(Runnable<'c>),
}

impl Checked<'_> {
    fn blocked(text: impl Into<String>) -> Self {
        Self::Ended(CallEnd::Output(CallOutput::blocked(text)))
    }
}

/// 可以运行的调用：它的工具、工具声明会改变什么，以及调用运行时的样子；
/// `Tool::prepare_arguments` 改写了参数时持有所有权。
struct Runnable<'c> {
    tool: Arc<dyn Tool>,
    effects: Effects,
    call: Cow<'c, ToolCall>,
}

/// `details` 能否放进事件。无法度量的值也丢弃。
fn details_fit(details: &Value) -> bool {
    serde_json::to_string(details).is_ok_and(|json| json.len() <= MAX_DETAILS_BYTES)
}

/// 运行先被取消时，调用为什么从未开始。
const CANCELLED_FIRST: &str = "the run was cancelled before this call started, so it had no effect.";

/// 被取消打断的调用的结果。与被崩溃打断的调用一样，有副作用的调用在停止之前可能已改变了状态。
fn interrupted(effects: Effects) -> &'static str {
    match effects {
        Effects::SideEffects => {
            "Interrupted: the run was cancelled while this call was running. It may have changed state; check the current state before running it again."
        }
        Effects::ReadOnly => {
            "Interrupted: the run was cancelled while this read-only call was running. It changed nothing; run it again if the result is still needed."
        }
    }
}

fn to_result(call: &ToolCall, outcome: CallOutput) -> ToolResultMessage {
    let CallOutput { output, duration_ms } = outcome;
    let content = match (output.content.is_empty(), output.is_error) {
        // 图片就是输出：在要求文本的地方，provider 会这样说明。
        (true, _) if !output.images.is_empty() => output.content,
        (false, _) => output.content,
        (true, true) => "(tool failed without output)".to_string(),
        (true, false) => "(no output)".to_string(),
    };
    ToolResultMessage {
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        content,
        images: output.images,
        is_error: output.is_error,
        timestamp: now_ms(),
        duration_ms,
        details: output.details,
        usage: output.usage,
    }
}
