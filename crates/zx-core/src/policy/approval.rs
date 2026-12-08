//! 对策略询问的工具调用的审批：谁回答、回答是什么，以及调用等待回答的关口与会话保存的授权。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::ai::ToolCall;
use crate::sync::lock;

/// 没有人回答审批时（[`ApprovalMode::Deny`]），调用被拒绝的原因。
pub(crate) const NO_HUMAN: &str = "no human is available to approve this call";

/// 策略询问一个工具调用时由谁回答。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApprovalMode {
    /// 没有人：调用立即被拒绝。默认值，用于无人值守的运行。
    #[default]
    Deny,
    /// 宿主：运行发出带请求 ID 的 `approval_requested`，并等待这么久，
    /// 等 [`Session::resolve_approval`](crate::Session::resolve_approval) 的回答。没有人及时回答、
    /// 或所属运行被取消的请求会被拒绝。等待时间大于零：不能用任何宿主都来不及回答的等待时间创建
    /// agent。
    Wait(Duration),
}

/// 宿主对审批请求的回答。会话级授权只涵盖完全相同的工具名与参数。在 JSON 中：
/// `{"approval":"allow_once"}`、`allow_session`，或带 `reason` 的 `deny`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "approval", content = "reason", rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    Deny(String),
}

/// 一个会话的审批：等待宿主回答的请求，以及宿主允许在会话剩余时间内运行的调用。只在内存中，
/// 从不记录；会话的句柄与它的运行共用它，所以宿主可以从任何任务中回答。
#[derive(Default)]
pub(crate) struct ApprovalGate {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// 等待中的请求，按 ID，以及每个请求的回答发往哪里。
    waiting: HashMap<String, oneshot::Sender<ApprovalDecision>>,
    /// 会话允许的调用：完全相同的工具名与参数。
    granted: Vec<(String, Value)>,
}

impl ApprovalGate {
    /// 宿主是否为会话允许了这个完全相同的调用。
    pub(crate) fn allows(&self, call: &ToolCall) -> bool {
        granted(&lock(&self.state).granted, call)
    }

    /// 在会话剩余时间内允许这个完全相同的调用。
    pub(crate) fn remember(&self, call: &ToolCall) {
        let mut state = lock(&self.state);
        if !granted(&state.granted, call) {
            state.granted.push((call.name.clone(), call.arguments.clone()));
        }
    }

    /// 开启一个等宿主回答的请求，带它自己的 ID（[`new_approval_id`]）。
    pub(crate) fn open(&self) -> Waiting<'_> {
        let id = new_approval_id();
        let (decide, answer) = oneshot::channel();
        lock(&self.state).waiting.insert(id.clone(), decide);
        Waiting { gate: self, id, answer }
    }

    /// 把 `decision` 交给请求 `id`。没有这样的请求在等待时返回 false：它已经被回答、已经超时，
    /// 或所属运行的取消结束了等待。即使回答也到达了请求，取消仍然算数。
    pub(crate) fn resolve(&self, id: &str, decision: ApprovalDecision) -> bool {
        let Some(decide) = lock(&self.state).waiting.remove(id) else {
            return false;
        };
        // 请求可能恰好在此时停止等待；那样就没有人接收这个回答。
        decide.send(decision).is_ok()
    }
}

/// 审批请求的新 ID：模型自己选择调用的 ID，可能重复，而迟到的回答不能送到另一个请求。
pub(crate) fn new_approval_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn granted(calls: &[(String, Value)], call: &ToolCall) -> bool {
    calls
        .iter()
        .any(|(name, arguments)| name == &call.name && arguments == &call.arguments)
}

/// 一个请求怎样结束。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ApprovalEnd {
    Decided(ApprovalDecision),
    /// 在这段时间内没有人回答。
    TimedOut(Duration),
    /// 请求等待期间运行被取消。
    Cancelled,
}

/// 等待宿主回答的请求。丢弃它就撤回了请求，所以之后到来的回答找不到它。
pub(crate) struct Waiting<'a> {
    gate: &'a ApprovalGate,
    id: String,
    answer: oneshot::Receiver<ApprovalDecision>,
}

impl Waiting<'_> {
    /// 请求的 ID，宿主用它回答。
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// 等待宿主的回答，最多 `timeout`，直到 `cancel` 被取消为止。超时的请求立即撤回；
    /// 如果恰在此前有回答取走了它（[`ApprovalGate::resolve`] 报告为已取走），就以那个回答结束。
    pub(crate) async fn wait(&mut self, timeout: Duration, cancel: &CancellationToken) -> ApprovalEnd {
        let end = tokio::select! {
            biased;
            () = cancel.cancelled() => ApprovalEnd::Cancelled,
            decision = &mut self.answer => match decision {
                Ok(decision) => ApprovalEnd::Decided(decision),
                // 只有这个请求自己的撤回，会让发送端不作回答就被丢弃。
                Err(_) => ApprovalEnd::Cancelled,
            },
            () = tokio::time::sleep(timeout) => ApprovalEnd::TimedOut(timeout),
        };
        if !matches!(end, ApprovalEnd::TimedOut(_)) {
            return end;
        }
        let withdrawn = lock(&self.gate.state).waiting.remove(&self.id).is_some();
        if withdrawn {
            return end;
        }
        // 取走请求的回答在取走之后立即发送。
        match (&mut self.answer).await {
            Ok(decision) => ApprovalEnd::Decided(decision),
            Err(_) => end,
        }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        lock(&self.gate.state).waiting.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::tool_call;

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn an_answer_reaches_the_request_it_names_once() {
        let gate = ApprovalGate::default();
        let mut request = gate.open();
        let id = request.id().to_string();

        assert!(!gate.resolve("another", ApprovalDecision::AllowOnce));
        assert!(gate.resolve(&id, ApprovalDecision::Deny("not now".into())));
        assert!(!gate.resolve(&id, ApprovalDecision::AllowOnce), "answered already");

        let end = request.wait(LONG, &CancellationToken::new()).await;
        assert_eq!(end, ApprovalEnd::Decided(ApprovalDecision::Deny("not now".into())));
    }

    #[tokio::test]
    async fn a_request_that_timed_out_takes_no_answer() {
        let gate = ApprovalGate::default();
        let brief = Duration::from_millis(1);
        let mut request = gate.open();

        let end = request.wait(brief, &CancellationToken::new()).await;

        assert_eq!(end, ApprovalEnd::TimedOut(brief));
        // 在超时时撤回，早于请求本身离开：宿主得知调用被拒绝了。
        assert!(!gate.resolve(request.id(), ApprovalDecision::AllowOnce));
    }

    #[tokio::test]
    async fn a_request_ends_by_its_timeout_or_the_runs_cancellation() {
        let gate = ApprovalGate::default();
        let brief = Duration::from_millis(1);
        let mut request = gate.open();
        assert_eq!(
            request.wait(brief, &CancellationToken::new()).await,
            ApprovalEnd::TimedOut(brief)
        );

        let mut request = gate.open();
        let cancel = CancellationToken::new();
        cancel.cancel();
        // 即使回答也已到达，取消仍然算数。
        assert!(gate.resolve(request.id(), ApprovalDecision::AllowOnce));
        assert_eq!(request.wait(LONG, &cancel).await, ApprovalEnd::Cancelled);
    }

    #[test]
    fn an_answer_after_the_request_was_withdrawn_finds_none() {
        let gate = ApprovalGate::default();
        let request = gate.open();
        let id = request.id().to_string();

        drop(request);

        assert!(!gate.resolve(&id, ApprovalDecision::AllowOnce));
    }

    #[test]
    fn a_session_grant_covers_the_exact_call_only() {
        let gate = ApprovalGate::default();
        let allowed = tool_call("bash", json!({"command": "ls"}));
        assert!(!gate.allows(&allowed));

        gate.remember(&allowed);
        gate.remember(&allowed);

        assert!(gate.allows(&allowed));
        assert!(!gate.allows(&tool_call("bash", json!({"command": "ls -l"}))));
        assert!(!gate.allows(&ToolCall {
            name: "other".into(),
            ..allowed.clone()
        }));
    }
}
