//! 服务端在模型回答之外说的话：回复文案，以及告诉模型其回答如何送达人的提示词段落。

use serde::Deserialize;

/// 告诉模型它在服务端运行的对话中看不到的情况的提示词段落：一条消息是谁说的，
/// 以及它写的所有内容中只有回答会发出，工具调用前的文字不会。agent 的指令不提任何宿主，所以由构建
/// agent 的宿主加上这一段。
pub(crate) const CONVERSATION_SECTION: &str = "conversation";
pub(crate) const CONVERSATION: &str = "You talk with people through a chat platform. In a group several people write, \
     and each message starts with its sender's name. Only your final answer to a message is posted there, not the \
     text you write before a tool call nor a tool's output, so the final answer must be complete on its own.";

/// 服务端在模型回答之外发出的文案。默认为英文；部署时设成其用户的语言，例如在程序 `zx-im` 的配置
/// im.toml 中（`[replies]`，字段用 camelCase，每个都可选）。
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Replies {
    /// 运行开始时发出，运行在一个回答之后继续时再次发出；由随后的回答或运行的结束方式替换。
    pub working: String,
    /// 回答另发在下面时替换 [`working`](Self::working)：在它之后发了审批卡片，这样回答最后读到；
    /// 或者是平台上有同伴的线程，它们听不到对消息的改动（[`ServerConfig::peers`](super::ServerConfig::peers)）。
    pub answer_below: String,
    /// 代替太长、不适合以消息阅读的回答，
    /// 该回答以文件发出（[`ServerConfig::long_answer_chars`](super::ServerConfig::long_answer_chars)）。
    pub answer_attached: String,
    /// 对话在等空闲的运行名额时发出。
    pub queued: String,
    /// 服务端或对话没有余量处理这条消息；它没有被接受。
    pub overloaded: String,
    /// 在服务端不服务的聊天里唯一的回答。
    pub unauthorized: String,
    /// 对非审批人点击的回答。
    pub not_approver: String,
    /// 用 `/cancel` 取消的运行，以及在等名额时对 `/cancel` 的回答。
    pub cancelled: String,
    /// 没有运行时对 `/cancel` 的回答。
    pub nothing_to_cancel: String,
    /// 对 `/new` 的回答：对话在新会话里继续。
    pub new_session: String,
    /// `/compact` 摘要了对话的较早部分。
    pub compacted: String,
    /// 没有足够旧、可以摘要的内容时对 `/compact` 的回答。
    pub nothing_to_compact: String,
    /// 有任务在运行或等待，或没有空闲运行名额时对 `/compact` 的回答。
    pub busy: String,
    /// 当天用量已用完时，对会开始工作的消息或 `/compact`
    /// 的回答（[`ServerConfig::daily`](super::ServerConfig::daily)）。
    pub daily_limit: String,
    /// 没有人说话时接下的同伴消息已到上限，对下一条的回答：它没有得到处理，对话在等人
    /// （[`ServerConfig::max_peer_turns`](super::ServerConfig::max_peer_turns)）。
    pub peer_limit: String,
    /// 没有文本就完成的运行。
    pub no_answer: String,
    /// 附在因输出上限被截断的回答后面。
    pub truncated: String,
    /// 模型请求预算用尽时附加。
    pub model_request_limit: String,
    /// token 预算用尽时附加。
    pub token_budget: String,
    /// 成本预算用尽时附加。
    pub cost_budget: String,
    /// 达到时间上限的运行。
    pub timed_out: String,
    /// 后接失败运行的错误。
    pub failed: String,
    /// 后接打不开的会话的错误。
    pub cannot_open: String,
    /// 被停机取消的运行。
    pub stopped: String,
    /// 服务端启动时，替换早先进程结束时没来得及替换而留下的状态；见
    /// [`ServerConfig::statuses`](super::ServerConfig::statuses)。
    pub interrupted: String,
}

impl Default for Replies {
    fn default() -> Self {
        Self {
            working: "Working…".into(),
            answer_below: "Done; the answer is below.".into(),
            answer_attached: "The answer is long, so it is posted as a file.".into(),
            queued: "Queued: as many tasks as allowed are running; this one starts when one ends.".into(),
            overloaded:
                "Too many pending messages or conversations; this message was not accepted. Please try again later."
                    .into(),
            unauthorized: "Not authorized: this chat is not on the service's list.".into(),
            not_approver: "Only listed approvers can allow or deny; this click has no effect.".into(),
            cancelled: "Cancelled.".into(),
            nothing_to_cancel: "Nothing is running.".into(),
            new_session: "Started a new conversation; earlier messages are no longer in its context.".into(),
            compacted: "Summarized the earlier part of the conversation; the summary now stands in for it.".into(),
            nothing_to_compact: "Nothing to summarize yet.".into(),
            busy: "A task is running; send this again once it has ended.".into(),
            daily_limit: "Today's usage limit is reached; please ask again after 00:00 UTC.".into(),
            peer_limit: "Paused: agents have gone back and forth here as often as allowed with nobody else speaking. \
                         Mention me to go on."
                .into(),
            no_answer: "(no answer)".into(),
            truncated: "(the answer reached the output limit and was cut off)".into(),
            model_request_limit: "(the model request limit was reached; the task is not finished)".into(),
            token_budget: "(the token budget was reached; the task is not finished)".into(),
            cost_budget: "(the cost budget was reached; the task is not finished)".into(),
            timed_out: "The run timed out; the task is not finished.".into(),
            failed: "The run failed: ".into(),
            cannot_open: "Cannot open the session: ".into(),
            stopped: "The service is stopping: this task was cancelled; please send it again later.".into(),
            interrupted: "The service restarted: this task did not finish; please send it again.".into(),
        }
    }
}
