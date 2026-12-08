//! 一次运行的追踪：它的钩子得知什么、给事件编号的序列，以及这些事件去往哪里：先到运行的读取方，
//! 再到观察它们的钩子。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::events::{EVENT_SCHEMA_VERSION, Emit, Event, EventKind};
use crate::guard::CancelSignal;
use crate::hooks::{HookChain, HookContext, HookError};
use crate::policy::PolicyContext;
use crate::sync::lock;
use crate::time::now_ms;

/// 一次运行的上下文：它的钩子与策略得知什么、给事件盖戳的信息，以及下一个序号。
pub(crate) struct RunTrace {
    session_id: String,
    run_id: String,
    cancel: CancellationToken,
    /// 运行接收另一个人的输入时整个替换，而不是修改：进行中的调用保留它得知的内容。
    told: Mutex<Told>,
    seq: AtomicU64,
}

/// 一次运行的钩子与策略得知什么：同一个运行，各自所见的样子。
struct Told {
    hook_context: Arc<HookContext>,
    policy_context: Arc<PolicyContext>,
}

impl Told {
    /// `hook_context` 告诉钩子的内容，以及给策略的同样内容。
    fn of(hook_context: HookContext) -> Self {
        let policy_context = PolicyContext {
            session_id: hook_context.session_id.clone(),
            run_id: hook_context.run_id.clone(),
            cwd: hook_context.cwd.clone(),
            labels: hook_context.labels.clone(),
            actor: hook_context.actor.clone(),
            cancel: CancelSignal::new(hook_context.cancel.token().clone()),
        };
        Self {
            hook_context: Arc::new(hook_context),
            policy_context: Arc::new(policy_context),
        }
    }
}

impl RunTrace {
    /// `context` 向钩子描述的运行：它的会话与 ID、目录与标签、它开始时回应的是谁的输入，
    /// 以及循环的队列与工具集。
    pub(crate) fn new(context: HookContext) -> Self {
        Self {
            session_id: context.session_id.clone(),
            run_id: context.run_id.clone(),
            cancel: context.cancel.token().clone(),
            told: Mutex::new(Told::of(context)),
            seq: AtomicU64::new(0),
        }
    }

    /// 这次运行的每个钩子此刻得知的内容。
    pub(crate) fn hook_context(&self) -> Arc<HookContext> {
        Arc::clone(&lock(&self.told).hook_context)
    }

    /// 这次运行的每个策略得知的内容：与钩子的是同一个运行。
    pub(crate) fn policy_context(&self) -> Arc<PolicyContext> {
        Arc::clone(&lock(&self.told).policy_context)
    }

    /// 运行接收 `actor` 发送的输入：从这里起，它的钩子与策略得知这一点。
    pub(crate) fn set_actor(&self, actor: Option<&str>) {
        let mut told = lock(&self.told);
        if told.hook_context.actor.as_deref() == actor {
            return;
        }
        let hook_context = HookContext {
            actor: actor.map(String::from),
            ..HookContext::clone(&told.hook_context)
        };
        *told = Told::of(hook_context);
    }

    /// 运行的取消。
    pub(crate) fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    /// 带下一个序号的事件。事件在读取方取出的事件中有了位置之后才盖戳，
    /// 所以读取方按序号顺序拿到它们。
    pub(crate) fn stamp(&self, event: EventKind) -> Event {
        Event {
            schema_version: EVENT_SCHEMA_VERSION,
            seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            at_ms: now_ms(),
            session_id: self.session_id.clone(),
            run_id: self.run_id.clone(),
            event,
        }
    }
}

/// 一次运行的事件去往哪里：由 `trace` 盖戳，经 `sender` 排入运行读取方的队列，
/// 再交给观察它们的 `hooks`。
#[derive(Clone, Copy)]
pub(crate) struct EventTarget<'a> {
    pub(crate) sender: &'a mpsc::Sender<Event>,
    pub(crate) trace: &'a RunTrace,
    pub(crate) hooks: &'a HookChain,
}

impl EventTarget<'_> {
    /// 给 `event` 盖戳，排入读取方的队列，再交给观察它的钩子。观察失败的钩子会被报告，
    /// 不会停止运行。读取方落后到运行能领先的最大距离时，等待。
    pub(crate) async fn emit(self, event: EventKind) {
        // 事件报告的内容已经记录；它在观察者看到之前排入读取方的队列，
        // 所以观察者失败的报告排在它之后。
        let Some(event) = self.queue(event).await else {
            return;
        };
        for error in self.hooks.on_event(&event, &self.trace.hook_context()).await {
            self.report_failure(error).await;
        }
    }

    /// 给 `event` 盖戳并排入读取方的队列。有钩子要观察它时，返回一份副本给钩子。
    async fn queue(self, event: EventKind) -> Option<Event> {
        // 先占位，再编号：同时发出事件的工具，仍按序号顺序到达读取方。
        let place = self.sender.reserve().await;
        let event = self.trace.stamp(event);
        let observed = (!self.hooks.is_empty()).then(|| event.clone());
        // 没有位置说明读取方已经不在了，运行也随之结束：再也没有人取它的事件。
        if let Ok(place) = place {
            place.send(event);
        }
        observed
    }

    /// 以 `hook_failed` 事件报告钩子失败，钩子像观察其他事件一样观察它；
    /// 被运行的取消停下的钩子不报告（[`HookError::is_cancelled`]）。返回它的描述。
    pub(crate) async fn report_failure(self, error: HookError) -> String {
        let text = error.to_string();
        if error.is_cancelled() {
            return text;
        }
        let report = EventKind::HookFailed {
            hook: error.hook,
            phase: error.phase,
            error: text.clone(),
        };
        if let Some(report) = self.queue(report).await {
            // 观察这份报告失败的钩子不再被报告：它在那份报告上同样会失败，没完没了。
            drop(self.hooks.on_event(&report, &self.trace.hook_context()).await);
        }
        text
    }
}

#[async_trait]
impl Emit for EventTarget<'_> {
    async fn emit(&self, event: EventKind) {
        // 固有方法，它按值接收目标。
        EventTarget::emit(*self, event).await;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;

    fn trace() -> RunTrace {
        RunTrace::new(HookContext::new(
            "session".into(),
            PathBuf::from("."),
            CancellationToken::new(),
        ))
    }

    #[test]
    fn hooks_and_policies_are_told_whose_input_the_run_answers_from_then_on() {
        let trace = trace();
        let before = trace.hook_context();
        assert_eq!(
            (before.actor.as_deref(), trace.policy_context().actor.as_deref()),
            (None, None)
        );

        trace.set_actor(Some("alice"));

        assert_eq!(before.actor, None, "a call under way keeps what it was told");
        let (hooks, policies) = (trace.hook_context(), trace.policy_context());
        assert_eq!(
            (hooks.actor.as_deref(), policies.actor.as_deref()),
            (Some("alice"), Some("alice"))
        );
        assert_eq!(
            (hooks.run_id.as_str(), policies.run_id.as_str()),
            (before.run_id.as_str(), before.run_id.as_str())
        );
        trace.set_actor(None);
        assert_eq!(trace.hook_context().actor, None);
    }

    #[test]
    fn the_envelope_shares_one_object_with_the_event() {
        let trace = trace();
        let first = trace.stamp(EventKind::AttemptStart { attempt: 1 });
        let second = trace.stamp(EventKind::StepStart { step: 1 });

        let value = serde_json::to_value(&second).unwrap();

        assert_eq!(value["schemaVersion"], EVENT_SCHEMA_VERSION);
        assert_eq!((first.seq, value["seq"].clone()), (1, json!(2)));
        assert_eq!(value["sessionId"], "session");
        assert_eq!(value["runId"], first.run_id.as_str());
        assert_eq!(
            (value["type"].clone(), value["step"].clone()),
            (json!("step_start"), json!(1))
        );
        assert!(value["atMs"].as_u64().is_some_and(|ms| ms >= first.at_ms));
        assert!(value.get("event").is_none(), "the event is not nested");
    }

    #[test]
    fn each_run_has_its_own_id_and_numbering() {
        let first = trace();
        let second = trace();
        first.stamp(EventKind::AttemptStart { attempt: 1 });

        let event = second.stamp(EventKind::AttemptStart { attempt: 1 });

        assert_eq!(event.seq, 1);
        assert_ne!(event.run_id, first.stamp(EventKind::AttemptStart { attempt: 1 }).run_id);
    }
}
