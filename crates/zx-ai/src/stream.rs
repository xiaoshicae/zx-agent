//! 流式回答的增量（pi: `AssistantMessageEvent`）。

use serde::Serialize;

/// 响应流式发送期间的增量输出。事件以 JSON 形式把它带给读者；这里没有代码把它读回。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Delta {
    /// 回答的更多文字。
    Text { text: String },
    /// 模型展示的更多推理。
    Thinking { text: String },
    /// 一个工具调用开始：它的 ID 与工具名。
    ToolCallStart { id: String, name: String },
    /// 调用参数的更多内容，是其 JSON 文本的一片。
    ToolCallArgs {
        /// 这些参数所属的 `ToolCallStart` 的 `id`。
        id: String,
        text: String,
    },
}
