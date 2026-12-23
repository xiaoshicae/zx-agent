//! 一次运行的追踪：它的钩子与策略得知什么、给事件编号的序列，以及这些事件去往哪里：
//! 先到运行的读取方，再到观察它们的钩子。

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::RunLink;
use crate::events::{EVENT_SCHEMA_VERSION, Emit, Event, EventKind};
use crate::hooks::{HookChain, HookContext, HookError};
use crate::policy::PolicyContext;
use crate::time::now_ms;

/// 一次运行的追踪。
pub(crate) struct RunTrace<'a> {
    link: &'a RunLink,
    hooks: &'a HookChain,
    /// 钩子得知的内容；`policy_context` 是给策略的同一个运行。
    hook_context: HookContext,
    policy_context: PolicyContext,
    /// 已编号的事件数。原子的，因为并行的工具经同一个共享借用发出事件。
    seq: AtomicU64,
}

impl<'a> RunTrace<'a> {
    /// `context` 向钩子描述的运行，事件经 `link` 送到它的读取方，再给 `hooks` 观察。
    pub(crate) fn new(link: &'a RunLink, hooks: &'a HookChain, context: HookContext) -> Self {
        Self {
            link,
            hooks,
            policy_context: PolicyContext {
                session_id: context.session_id.clone(),
                run_id: context.run_id.clone(),
                cwd: context.cwd.clone(),
                labels: context.labels.clone(),
                actor: context.actor.clone(),
                cancel: context.cancel.clone(),
            },
            hook_context: context,
            seq: AtomicU64::new(0),
        }
    }

    /// 这次运行的每个钩子此刻得知的内容。
    pub(crate) fn hook_context(&self) -> &HookContext {
        &self.hook_context
    }

    /// 这次运行的每个策略得知的内容：与钩子的是同一个运行。
    pub(crate) fn policy_context(&self) -> &PolicyContext {
        &self.policy_context
    }

    /// 运行接收 `actor` 发送的输入：从这里起，它的钩子与策略得知这一点。
    pub(crate) fn set_actor(&mut self, actor: Option<&str>) {
        self.hook_context.actor = actor.map(String::from);
        self.policy_context.actor = actor.map(String::from);
    }

    /// 运行的取消。
    pub(crate) fn cancel(&self) -> &CancellationToken {
        self.hook_context.cancel.token()
    }

    /// 是否由运行自己的时间上限取消：调用方没有取消它。
    pub(crate) fn timed_out(&self) -> bool {
        self.cancel().is_cancelled() && !self.link.cancel.is_cancelled()
    }

    /// 带下一个序号的事件。事件在读取方取出的事件中有了位置之后才盖戳，
    /// 所以读取方按序号顺序拿到它们。
    fn stamp(&self, event: EventKind) -> Event {
        Event {
            schema_version: EVENT_SCHEMA_VERSION,
            seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            at_ms: now_ms(),
            session_id: self.hook_context.session_id.clone(),
            run_id: self.hook_context.run_id.clone(),
            event,
        }
    }

    /// 给 `event` 盖戳，排入读取方的队列，再交给观察它的钩子。观察失败的钩子会被报告，
    /// 不会停止运行。读取方落后到运行能领先的最大距离时，等待。
    pub(crate) async fn emit(&self, event: EventKind) {
        // 事件报告的内容已经记录；它在观察者看到之前排入读取方的队列，
        // 所以观察者失败的报告排在它之后。
        let Some(event) = self.queue(event).await else {
            return;
        };
        for error in self.hooks.on_event(&event, &self.hook_context).await {
            self.report_failure(error).await;
        }
    }

    /// 给 `event` 盖戳并排入读取方的队列。有钩子要观察它时，返回一份副本给钩子。
    async fn queue(&self, event: EventKind) -> Option<Event> {
        // 先占位，再编号：同时发出事件的工具，仍按序号顺序到达读取方。
        let place = self.link.sender.reserve().await;
        let event = self.stamp(event);
        let observed = (!self.hooks.is_empty()).then(|| event.clone());
        // 没有位置说明读取方已经不在了，运行也随之结束：再也没有人取它的事件。
        if let Ok(place) = place {
            place.send(event);
        }
        observed
    }

    /// 以 `hook_failed` 事件报告钩子失败，钩子像观察其他事件一样观察它；
    /// 被运行的取消停下的钩子不报告（[`HookError::is_cancelled`]）。返回它的描述。
    pub(crate) async fn report_failure(&self, error: HookError) -> String {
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
            drop(self.hooks.on_event(&report, &self.hook_context).await);
        }
        text
    }
}

#[async_trait]
impl Emit for RunTrace<'_> {
    async fn emit(&self, event: EventKind) {
        // 固有方法：它不装箱。
        RunTrace::emit(self, event).await;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;

    fn link() -> RunLink {
        let (sender, _) = mpsc::channel(1);
        RunLink {
            id: "run".into(),
            cancel: CancellationToken::new(),
            sender,
        }
    }

    fn context() -> HookContext {
        HookContext::new("session".into(), PathBuf::from("."), CancellationToken::new())
    }

    #[test]
    fn hooks_and_policies_are_told_whose_input_the_run_answers_from_then_on() {
        let (link, hooks) = (link(), HookChain::new());
        let mut trace = RunTrace::new(&link, &hooks, context());
        assert_eq!(
            (&trace.hook_context().actor, &trace.policy_context().actor),
            (&None, &None)
        );
        assert_eq!(trace.hook_context().run_id, trace.policy_context().run_id);

        trace.set_actor(Some("alice"));
        assert_eq!(
            (
                trace.hook_context().actor.as_deref(),
                trace.policy_context().actor.as_deref()
            ),
            (Some("alice"), Some("alice"))
        );

        trace.set_actor(None);
        assert_eq!(trace.hook_context().actor, None);
    }

    #[test]
    fn the_envelope_shares_one_object_with_the_event() {
        let (link, hooks) = (link(), HookChain::new());
        let trace = RunTrace::new(&link, &hooks, context());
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
}
