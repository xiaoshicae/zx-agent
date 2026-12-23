//! 一个对话的待处理输入份额：同时可以有多少条消息、多少字节文本在等它的会话。消息在 router
//! 接收时预留份额，经过 worker 的队列一直带进会话的队列，与它在 backlog 中的回执一起持有，
//! 直到会话记录下它或它被丢弃。不被接受的消息，告诉运维人员时会指明它碰到的上限。

use std::num::NonZeroUsize;
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// 一个对话待处理消息的份额：条数，以及其 UTF-8 文本的字节数。
#[derive(Clone)]
pub(super) struct InputBudget {
    messages: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

/// 一条消息在 [`InputBudget`] 中的份额，丢弃时归还。
pub(super) type InputPermit = (OwnedSemaphorePermit, OwnedSemaphorePermit);

impl InputBudget {
    pub(super) fn new(max_messages: NonZeroUsize, max_bytes: NonZeroUsize) -> Self {
        Self {
            messages: Arc::new(Semaphore::new(max_messages.get())),
            bytes: Arc::new(Semaphore::new(max_bytes.get())),
        }
    }

    /// 为一条 `bytes` 字节的消息预留；会超出任一上限时为 `None`。
    pub(super) fn try_reserve(&self, bytes: usize) -> Option<InputPermit> {
        let message = Arc::clone(&self.messages).try_acquire_owned().ok()?;
        let bytes = u32::try_from(bytes).ok()?;
        let bytes = Arc::clone(&self.bytes).try_acquire_many_owned(bytes).ok()?;
        Some((message, bytes))
    }
}

/// 不被接受的消息碰到的是哪个上限。
#[derive(Clone, Copy)]
pub(super) enum Limit {
    /// 这条消息自己的文本就超过了 `max_pending_bytes`。
    MessageBytes,
    /// 对话已有 `max_pending_messages` 条待处理消息，或 `max_pending_bytes`
    /// 以内已放不下这条消息的文本。
    Pending,
    /// 对话的收件箱满了：它的 worker 接收输入比输入到来得慢。
    Inbox,
    /// 已在服务 `max_conversations` 个对话。
    Conversations,
}

impl Limit {
    /// 消息因这个上限不被接受时告诉运维人员的内容，其中指明设置它的
    /// [`ServerConfig`](super::ServerConfig) 字段。
    pub(super) fn refusal(self) -> &'static str {
        match self {
            Self::MessageBytes => "message not accepted: its text is longer than max_pending_bytes",
            Self::Pending => {
                "message not accepted: the conversation has max_pending_messages messages, or max_pending_bytes bytes, pending"
            }
            Self::Inbox => "message not accepted: the conversation's inbox is full",
            Self::Conversations => "message not accepted: max_conversations conversations are served",
        }
    }
}

#[cfg(test)]
mod tests {
    use zx_core::input::{Input, InputQueues, PendingInput};

    use super::*;

    #[test]
    fn a_message_holds_its_share_until_its_session_has_it() {
        let budget = InputBudget::new(2.try_into().unwrap(), 6.try_into().unwrap());
        assert!(budget.try_reserve(7).is_none(), "longer than all the bytes");
        let queues = InputQueues::default();
        queues.steer(PendingInput::held("中文", budget.try_reserve(6).unwrap()));
        assert!(budget.try_reserve(1).is_none(), "no bytes are left");
        // 在队列之间移动不会归还份额。
        for pending in queues.take_all() {
            queues.follow_up(pending);
        }
        let empty = budget.try_reserve(0).unwrap();
        assert!(budget.try_reserve(0).is_none(), "both messages are taken");
        drop(empty);
        let taken: Vec<Input> = queues.take_all().into_iter().map(PendingInput::into_input).collect();
        assert_eq!(taken, [Input::from("中文")]);
        assert!(budget.try_reserve(6).is_some());
    }
}
