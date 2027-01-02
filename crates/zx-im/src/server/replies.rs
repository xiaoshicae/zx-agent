//! 服务端在模型回答之外发出的文案。

use serde::Deserialize;

/// 服务端在模型回答之外发出的文案。默认为英文；部署时设成其用户的语言，例如在程序 `zx-im` 的配置
/// im.toml 中（`[replies]`，字段用 camelCase，每个都可选）。
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Replies {
    /// 工作进行中，状态卡片的标题。
    pub working: String,
    /// 工作有了回答之后，状态卡片的标题，后接用时；没有用过工具的工作，卡片直接删除。
    pub finished: String,
    /// 工作没有给出回答就结束之后，状态卡片的标题，后接用时；原因另发一条消息。
    pub unfinished: String,
    /// 代替太长、不适合以消息阅读的回答，该回答以文件发出
    /// （[`ServerConfig::long_answer_chars`](super::ServerConfig::long_answer_chars)）。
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
    /// 当天用量已用完时，对会开始工作的消息或 `/compact` 的回答
    /// （[`ServerConfig::daily`](super::ServerConfig::daily)）。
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
    /// 失败或超时的运行下面的按钮；点了就把这句话当作人说的，在原来的会话里接着做。
    pub retry: String,
    /// 后接打不开的会话的错误。
    pub cannot_open: String,
    /// 停机打断了工作，下次启动接着做。[`ServerConfig::backlog`](super::ServerConfig::backlog)
    /// 不比进程活得久时没有人接着做，宿主应改成请人重新发送。
    pub stopped: String,
    /// 停机或崩溃打断了工作，而且不能接着做：例如接着做了几次，进程每次都没等它做完就结束了。
    pub interrupted: String,
}

impl Default for Replies {
    fn default() -> Self {
        Self {
            working: "Working…".into(),
            finished: "Done".into(),
            unfinished: "Not finished".into(),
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
            retry: "Retry".into(),
            cannot_open: "Cannot open the session: ".into(),
            stopped: "The service is restarting: this task goes on once it is back.".into(),
            interrupted: "The service restarted: this task did not finish; please send it again.".into(),
        }
    }
}
