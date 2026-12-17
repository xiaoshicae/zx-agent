//! 流式响应的事件（pi: `AssistantMessageEvent`）。

use serde::Serialize;

use crate::message::AssistantMessage;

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

/// 一个流式响应的事件协议（pi: `AssistantMessageEvent`，其中的 `done` 与 `error`
/// 在这里是同一个事件）。
///
/// 一个流恰好以一个 `End` 结束。
#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    /// 服务端接受了请求。请求在此之前失败时没有这个事件。
    Start,
    /// 回答的下一片。
    Delta(Delta),
    /// 响应，不论是什么结束了它：它的 `stop_reason` 说明回答是完成、失败还是被取消。装箱，
    /// 这样每个增量（每片输出一个）不必占一整条消息的大小。
    End(Box<AssistantMessage>),
}
