//! 就一个工具调用询问已注册策略的链：每个策略受它的超时与运行的取消约束，无法回答的策略拒绝调用。

use std::sync::Arc;
use std::time::Duration;

use super::{PolicyContext, PolicyDecision, ToolPolicy};
use crate::ai::ToolCall;
use crate::guard::{Priority, bounded};

/// 宿主没有另给时，一次策略检查的时间界限。
pub const DEFAULT_POLICY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Registered {
    name: String,
    policy: Arc<dyn ToolPolicy>,
    timeout: Duration,
}

/// agent 的策略，按注册顺序询问。最严的决定生效，所以顺序永远不会放宽决定：拒绝结束检查，
/// 询问压过允许。克隆出的是同样策略的链：agent 的每个会话询问一份。
#[derive(Clone, Default)]
pub struct PolicyChain {
    policies: Vec<Registered>,
}

impl PolicyChain {
    /// 没有策略的链，允许所有调用。
    pub fn new() -> Self {
        Self::default()
    }

    /// 添加 `policy`，它无法回答时，拒绝原因中称它为 `name`。
    /// 它的每次检查受 [`DEFAULT_POLICY_TIMEOUT`] 约束。
    pub fn push(&mut self, name: impl Into<String>, policy: Arc<dyn ToolPolicy>) {
        self.push_with_timeout(name, policy, DEFAULT_POLICY_TIMEOUT);
    }

    /// 像 [`push`](Self::push) 一样添加 `policy`，每次检查受 `timeout` 约束。
    pub fn push_with_timeout(&mut self, name: impl Into<String>, policy: Arc<dyn ToolPolicy>, timeout: Duration) {
        self.policies.push(Registered {
            name: name.into(),
            policy,
            timeout,
        });
    }

    /// 对 `call` 的决定：第一个拒绝，否则第一个询问，否则允许。panic、
    /// 超时或被取消打断的策略拒绝这个调用，原因中写明它。
    pub(crate) async fn check(&self, call: &ToolCall, ctx: &PolicyContext) -> PolicyDecision {
        let mut strictest = PolicyDecision::Allow;
        for entry in &self.policies {
            let checked = bounded(
                entry.policy.check(call, ctx),
                entry.timeout,
                ctx.cancel.token(),
                Priority::Cancellation,
            )
            .await;
            let decision = match checked {
                Ok(decision) => decision,
                Err(stopped) => PolicyDecision::Deny(format!("policy {} {stopped}", entry.name)),
            };
            match decision {
                PolicyDecision::Deny(_) => return decision,
                PolicyDecision::Ask(_) if matches!(strictest, PolicyDecision::Allow) => strictest = decision,
                PolicyDecision::Ask(_) | PolicyDecision::Allow => {}
            }
        }
        strictest
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::test_support::tool_call;

    fn context() -> PolicyContext {
        PolicyContext::new("session".into(), PathBuf::from("."), CancellationToken::new())
    }

    struct Decides {
        decision: PolicyDecision,
        index: usize,
        seen: Arc<Mutex<Vec<usize>>>,
    }

    #[async_trait]
    impl ToolPolicy for Decides {
        async fn check(&self, _call: &ToolCall, _ctx: &PolicyContext) -> PolicyDecision {
            self.seen.lock().unwrap().push(self.index);
            self.decision.clone()
        }
    }

    #[tokio::test]
    async fn the_strictest_decision_stands_in_registration_order() {
        for (decisions, expected, visited) in [
            (
                vec![
                    PolicyDecision::Allow,
                    PolicyDecision::Ask("first".into()),
                    PolicyDecision::Ask("second".into()),
                ],
                PolicyDecision::Ask("first".into()),
                vec![0, 1, 2],
            ),
            (
                vec![
                    PolicyDecision::Ask("ask".into()),
                    PolicyDecision::Allow,
                    PolicyDecision::Deny("deny".into()),
                ],
                PolicyDecision::Deny("deny".into()),
                vec![0, 1, 2],
            ),
            (
                vec![PolicyDecision::Deny("first".into()), PolicyDecision::Allow],
                PolicyDecision::Deny("first".into()),
                vec![0],
            ),
        ] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let mut chain = PolicyChain::new();
            for (index, decision) in decisions.into_iter().enumerate() {
                chain.push(
                    format!("policy{index}"),
                    Arc::new(Decides {
                        decision,
                        index,
                        seen: seen.clone(),
                    }),
                );
            }
            assert_eq!(chain.check(&tool_call("echo", json!({})), &context()).await, expected);
            assert_eq!(*seen.lock().unwrap(), visited);
        }
    }

    #[tokio::test]
    async fn no_policy_allows_every_call() {
        let chain = PolicyChain::new();
        assert_eq!(
            chain.check(&tool_call("echo", json!({})), &context()).await,
            PolicyDecision::Allow
        );
    }

    struct Never;

    #[async_trait]
    impl ToolPolicy for Never {
        async fn check(&self, _call: &ToolCall, _ctx: &PolicyContext) -> PolicyDecision {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn a_policy_past_its_timeout_denies_the_call_and_the_reason_names_it() {
        let mut chain = PolicyChain::new();
        chain.push_with_timeout("slow", Arc::new(Never), Duration::from_millis(1));
        assert_eq!(
            chain.check(&tool_call("echo", json!({})), &context()).await,
            PolicyDecision::Deny("policy slow timed out after 1ms".into())
        );
    }

    struct Panics;

    #[async_trait]
    impl ToolPolicy for Panics {
        async fn check(&self, _call: &ToolCall, _ctx: &PolicyContext) -> PolicyDecision {
            panic!("policy bug");
        }
    }

    #[tokio::test]
    async fn a_panicking_policy_denies_the_call_whatever_the_others_allow() {
        let mut chain = PolicyChain::new();
        chain.push("broken", Arc::new(Panics));
        assert_eq!(
            chain.check(&tool_call("echo", json!({})), &context()).await,
            PolicyDecision::Deny("policy broken panicked".into())
        );
    }

    #[tokio::test]
    async fn a_cancelled_run_denies_the_call_a_policy_is_still_checking() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let ctx = PolicyContext::new("session".into(), PathBuf::from("."), cancel);
        let mut chain = PolicyChain::new();
        chain.push("waiting", Arc::new(Never));
        assert_eq!(
            chain.check(&tool_call("echo", json!({})), &ctx).await,
            PolicyDecision::Deny("policy waiting was cancelled".into())
        );
    }
}
