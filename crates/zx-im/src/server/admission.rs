//! 一个对话的待处理输入份额：同时可以有多少条消息、多少字节文本在等它的会话。消息在 router
//! 接收时预留份额，经过 worker 的队列一直带进会话的队列，与它在 backlog 中的回执一起持有，
//! 直到会话记录下它或它被丢弃。不被接受的消息，告诉运维人员时会指明它碰到的上限。

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use zx_util::sync::lock;

/// 一个对话待处理消息及其 UTF-8 文本字节数的上限。router 与 worker 会并发地从中预留。
#[derive(Debug)]
pub(super) struct InputBudget {
    max_messages: usize,
    max_bytes: usize,
    used: Mutex<Used>,
}

/// 预算当前已预留的量。
#[derive(Debug, Default)]
struct Used {
    messages: usize,
    /// 其文本的 UTF-8 字节数。
    bytes: usize,
}

impl InputBudget {
    pub(super) fn new(max_messages: NonZeroUsize, max_bytes: NonZeroUsize) -> Self {
        Self {
            max_messages: max_messages.get(),
            max_bytes: max_bytes.get(),
            used: Mutex::default(),
        }
    }

    /// 为一条 `bytes` 字节的消息预留；会超出任一上限时为 `None`。丢弃许可时两者都归还。
    pub(super) fn try_reserve(self: &Arc<Self>, bytes: usize) -> Option<InputPermit> {
        let mut used = lock(&self.used);
        if used.messages >= self.max_messages || bytes > self.max_bytes - used.bytes {
            return None;
        }
        used.messages += 1;
        used.bytes += bytes;
        Some(InputPermit {
            budget: Arc::clone(self),
            bytes,
        })
    }

    /// 此刻已预留的消息数与文本字节数。
    #[cfg(test)]
    fn reserved(&self) -> (usize, usize) {
        let used = lock(&self.used);
        (used.messages, used.bytes)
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

/// 一条消息在 [`InputBudget`] 中的份额，丢弃时归还。它随消息移动、从不复制，
/// 所以消息在队列之间移动不会多占份额。
#[derive(Debug)]
pub(super) struct InputPermit {
    budget: Arc<InputBudget>,
    bytes: usize,
}

impl InputPermit {
    /// 把这份额度调整为 `bytes`，即会话将记录的消息文本的大小，可能因加上发送人的名字而变大；
    /// 预算放不下更大的文本时为 `None`，份额被归还。
    pub(super) fn resize(mut self, bytes: usize) -> Option<Self> {
        {
            let mut used = lock(&self.budget.used);
            let without = used.bytes - self.bytes;
            if bytes > self.budget.max_bytes - without {
                return None;
            }
            used.bytes = without + bytes;
            self.bytes = bytes;
        }
        Some(self)
    }
}

impl Drop for InputPermit {
    fn drop(&mut self) {
        let mut used = lock(&self.budget.used);
        used.messages -= 1;
        used.bytes -= self.bytes;
    }
}

#[cfg(test)]
mod tests {
    use zx_agent::input::{Input, InputQueues, PendingInput};

    use super::*;

    fn budget(count: usize, bytes: usize) -> Arc<InputBudget> {
        Arc::new(InputBudget::new(count.try_into().unwrap(), bytes.try_into().unwrap()))
    }

    #[test]
    fn moving_between_queues_keeps_one_reservation() {
        let budget = budget(1, 6);
        let permit = budget.try_reserve(6).unwrap();
        assert!(budget.try_reserve(0).is_none());
        let queues = InputQueues::default();
        queues.steer(PendingInput::held("中文", permit.resize("中文".len()).unwrap()));
        assert_eq!(budget.reserved(), (1, 6));
        for pending in queues.take_all() {
            assert!(budget.try_reserve(1).is_none(), "taken back, still reserved");
            queues.follow_up(pending);
        }
        assert_eq!(budget.reserved(), (1, 6));
        let taken: Vec<Input> = queues.take_all().into_iter().map(PendingInput::into_input).collect();
        assert_eq!(taken, [Input::from("中文")]);
        assert_eq!(budget.reserved(), (0, 0));
    }

    #[test]
    fn a_name_that_does_not_fit_returns_the_reservation() {
        let budget = budget(2, 6);
        let first = budget.try_reserve(3).unwrap();
        let second = budget.try_reserve(3).unwrap();
        assert!(first.resize("name:abc".len()).is_none());
        assert_eq!(budget.reserved(), (1, 3));
        drop(second);
        assert_eq!(budget.reserved(), (0, 0));
    }

    #[test]
    fn a_shrunk_reservation_returns_the_difference() {
        let budget = budget(2, 6);
        let shrunk = budget.try_reserve(6).unwrap().resize(1).unwrap();
        assert_eq!(budget.reserved(), (1, 1));
        drop(shrunk);
        assert_eq!(budget.reserved(), (0, 0));
    }

    #[test]
    fn withdrawn_input_returns_its_share() {
        let budget = budget(2, 6);
        let queues = InputQueues::default();
        queues.steer(PendingInput::held("a", budget.try_reserve(1).unwrap()));
        queues.follow_up(PendingInput::held("12345", budget.try_reserve(5).unwrap()));
        assert!(budget.try_reserve(0).is_none());
        assert!(queues.withdraw(&"a".into()));
        assert_eq!(budget.reserved(), (1, 5));
        drop(queues);
        assert_eq!(budget.reserved(), (0, 0));
    }

    #[test]
    fn concurrent_producers_cannot_pass_either_limit() {
        let budget = budget(8, 18);
        let permits = std::thread::scope(|scope| {
            let producers: Vec<_> = (0..16)
                .map(|_| {
                    let budget = Arc::clone(&budget);
                    scope.spawn(move || budget.try_reserve(3))
                })
                .collect();
            producers
                .into_iter()
                .filter_map(|producer| producer.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(permits.len(), 6);
        assert_eq!(budget.reserved(), (6, 18));
        drop(permits);
        assert_eq!(budget.reserved(), (0, 0));
    }
}
