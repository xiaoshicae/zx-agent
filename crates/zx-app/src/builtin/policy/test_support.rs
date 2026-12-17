//! 策略的测试共用的东西。

use serde_json::Value;
use zx_core::policy::PolicyDecision;

use crate::builtin::ai::ToolCall;

/// 以 `arguments` 调用工具 `name`。
pub(super) fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "c1".into(),
        name: name.into(),
        arguments,
        arguments_error: None,
    }
}

/// `decision` 是否拒绝调用。
pub(super) fn denied(decision: &PolicyDecision) -> bool {
    matches!(decision, PolicyDecision::Deny(_))
}
