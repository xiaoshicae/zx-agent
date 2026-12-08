//! 内核几个模块的单元测试共用的东西。

use serde_json::Value;

use crate::ai::ToolCall;

/// 以 `arguments` 调用工具 `name` 的调用 `c`。
pub(crate) fn tool_call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "c".into(),
        name: name.into(),
        arguments,
        arguments_error: None,
    }
}
