//! 给一次运行的消息：启动它的那条，以及运行期间注入的；保存它们的队列；以及扩展要求循环保存的记录。

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::ai::Image;
use crate::sync::lock;
use crate::transcript::{CustomMessage, CustomType};

/// 前端或扩展为运行排队的消息（pi: `AgentMessage`）。
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    /// 人发送的文本。它经过 `on_input` 钩子，记录为用户消息。
    /// 字符串可以转换成不带图片与发送者的这种输入。
    User {
        text: String,
        /// 随文本发送的图片，由宿主调整到模型 API 的限制之内（`zx_app::builtin::images`）。
        /// 它们按原样随消息记录：输入钩子只看到文本。
        images: Vec<Image>,
        /// 由谁发送，按宿主对它所服务的人的称呼，例如多人与同一个会话交谈的聊天中的用户 ID；
        /// 宿主不说明时为 `None`。内核把它随消息记录，
        /// 并告诉钩子与策略（[`RunContext::actor`](crate::RunContext::actor)）；内核不据此做任何决定，
        /// 模型也看不到它。
        actor: Option<String>,
    },
    /// 来自扩展的消息（pi: `sendMessage`）。它记录为 `custom_message` 条目，不经过输入钩子，
    /// 模型把它看作用户消息。
    Custom(CustomMessage),
}

impl From<String> for Input {
    fn from(text: String) -> Self {
        Self::User {
            text,
            images: Vec::new(),
            actor: None,
        }
    }
}

impl From<&str> for Input {
    fn from(text: &str) -> Self {
        Self::from(text.to_string())
    }
}

/// 在队列中等待的输入，或用于启动运行的输入（[`Session::send`](crate::Session::send)），
/// 以及宿主附在它上面的东西（如果有）：一个占位（hold），例如宿主容量的一份，在输入离开队列时结束：
/// 输入被记录、被撤回或被不带占位地取走（[`PendingInput::into_input`]），或者队列被丢弃时。
/// 结束占位就是丢弃它，且从不在持有队列锁时进行。
#[derive(Debug)]
pub struct PendingInput {
    input: Input,
    hold: Option<Box<dyn Any + Send>>,
}

impl PendingInput {
    /// 带有 `hold` 的 `input`，占位在输入等待期间一直存在。
    pub fn held(input: impl Into<Input>, hold: impl Any + Send) -> Self {
        Self {
            input: input.into(),
            hold: Some(Box::new(hold)),
        }
    }

    /// 等待中的输入。
    pub fn input(&self) -> &Input {
        &self.input
    }

    /// 取出输入，并结束它的占位。
    pub fn into_input(self) -> Input {
        self.input
    }

    /// 取出输入及其占位，占位重新归宿主所有：供把几条输入合成一条、
    /// 并让它们的占位随之保留的宿主使用。
    pub fn into_parts(self) -> (Input, Option<Box<dyn Any + Send>>) {
        (self.input, self.hold)
    }
}

impl From<Input> for PendingInput {
    fn from(input: Input) -> Self {
        Self { input, hold: None }
    }
}

impl From<String> for PendingInput {
    fn from(text: String) -> Self {
        Self::from(Input::from(text))
    }
}

impl From<&str> for PendingInput {
    fn from(text: &str) -> Self {
        Self::from(Input::from(text))
    }
}

/// 运行每次从任一队列取多少条排队的消息（pi: `QueueMode`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QueueMode {
    /// 在下一次请求之前取出所有排队的消息，最早的在前。
    #[default]
    All,
    /// 只取最早的一条；其余的等待之后的请求，这样每条都有自己的一步（pi 的默认）。
    OneAtATime,
}

/// 一条排队的消息在它的 [`InputQueues`] 中的身份：排队时得到，用它移除的就是那一条，
/// 不论队列里有没有内容相同的别的消息。只对给出它的那组队列有意义。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueuedId(u64);

/// 队列中的一条消息，带着它的身份。
#[derive(Debug)]
struct Queued {
    id: QueuedId,
    pending: PendingInput,
}

/// 两个输入队列中的一个，最早的消息在前。
type Lane = Mutex<VecDeque<Queued>>;

/// 扩展在运行期间请求的一条记录，保存到循环能写入它时。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingEntry {
    pub(crate) custom_type: CustomType,
    pub(crate) data: Value,
}

/// 注入正在运行的循环的消息，以及运行占有会话期间扩展追加的自定义条目。
///
/// - 插话（steering）在每一步之后取出，在下一次模型请求之前进入对话，此时任务仍在进行。
/// - 后续消息（follow-up）只在 agent 本会停止时才取出。
/// - 两个队列都可以一次取出全部消息或一次一条（[`QueueMode`]）。
/// - 自定义条目在下一步开始时，或运行结束时记录。
#[derive(Debug, Default)]
pub struct InputQueues {
    steering: Lane,
    follow_up: Lane,
    /// 已给出的身份数，也就是下一条消息的身份。
    queued: AtomicU64,
    mode: Mutex<QueueMode>,
    entries: Mutex<VecDeque<PendingEntry>>,
}

impl InputQueues {
    /// 为当前任务的下一步排队一条消息：人的文本、任意 [`Input`]，
    /// 或带宿主占位的输入（[`PendingInput::held`]）。返回它的身份，供 [`remove`](Self::remove) 撤回它。
    pub fn steer(&self, message: impl Into<PendingInput>) -> QueuedId {
        // 转换是宿主代码：它在锁住队列之前运行。
        self.push(Queue::Steering, message.into())
    }

    /// 排队一条消息，在当前任务完成之后取出，参数与返回值同 [`steer`](Self::steer)。
    pub fn follow_up(&self, message: impl Into<PendingInput>) -> QueuedId {
        self.push(Queue::FollowUp, message.into())
    }

    /// 把 `pending` 排在 `queue` 末尾，给它一个新的身份。
    fn push(&self, queue: Queue, pending: PendingInput) -> QueuedId {
        let id = QueuedId(self.queued.fetch_add(1, Ordering::Relaxed));
        lock(self.lane(queue)).push_back(Queued { id, pending });
        id
    }

    /// 请求循环在下一步开始时、或运行结束时记录扩展的状态（pi: `appendEntry`）。没有运行时，
    /// 条目等待下一次运行；空闲的宿主改为直接经由会话记录。
    pub fn append_custom_entry(&self, custom_type: CustomType, data: Value) {
        lock(&self.entries).push_back(PendingEntry { custom_type, data });
    }

    /// 排队的消息怎样取出。
    pub fn mode(&self) -> QueueMode {
        *lock(&self.mode)
    }

    /// 修改排队消息的取出方式，从循环下一次查看时生效。
    pub fn set_mode(&self, mode: QueueMode) {
        *lock(&self.mode) = mode;
    }

    /// 把消息 `id` 移出队列，并结束它的占位：宿主这样撤回它（pi: 排队提交的 `abort`），
    /// 循环在会话记录它之后也这样移除它。返回它是否还在队列中。运行期间也可以使用；
    /// 循环已经取走的消息仍会被记录，因为它要记录之后才离开队列。
    pub fn remove(&self, id: QueuedId) -> bool {
        [Queue::Steering, Queue::FollowUp].into_iter().any(|queue| {
            // 占位在释放队列锁之后结束。
            let removed = {
                let mut messages = lock(self.lane(queue));
                let index = messages.iter().position(|queued| queued.id == id);
                index.and_then(|index| messages.remove(index))
            };
            removed.is_some()
        })
    }

    /// 取出所有排队的消息及其占位：先是插话，再是后续消息，各自最早的在前。
    /// 把消息移入自己队列的宿主让占位随之保留。
    pub fn take_all(&self) -> Vec<PendingInput> {
        let mut messages = Self::take(&self.steering);
        messages.extend(Self::take(&self.follow_up));
        messages
    }

    /// `lane` 中的全部内容，在持有它的锁时取出，释放锁之后交出。
    fn take(lane: &Lane) -> Vec<PendingInput> {
        lock(lane).drain(..).map(|queued| queued.pending).collect()
    }

    /// 有多少条目在等待记录。
    pub(crate) fn pending_entries(&self) -> usize {
        lock(&self.entries).len()
    }

    /// 取出等待记录的最早的条目。逐条取出，所以记录在中途停下时，后面的仍留给下一次运行。
    pub(crate) fn take_entry(&self) -> Option<PendingEntry> {
        lock(&self.entries).pop_front()
    }

    /// `queue` 中最早的消息与它的身份，留在原处：循环只在会话记录它之后才移除它，
    /// 所以被取消或丢弃的运行没有记录的输入仍在队列中，留给下一次运行。
    pub(crate) fn front(&self, queue: Queue) -> Option<(QueuedId, Input)> {
        lock(self.lane(queue))
            .front()
            .map(|queued| (queued.id, queued.pending.input.clone()))
    }

    pub(crate) fn has(&self, queue: Queue) -> bool {
        !lock(self.lane(queue)).is_empty()
    }

    fn lane(&self, queue: Queue) -> &Lane {
        match queue {
            Queue::Steering => &self.steering,
            Queue::FollowUp => &self.follow_up,
        }
    }
}

/// 两个输入队列之一。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Queue {
    Steering,
    FollowUp,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// `messages` 中的输入，它们的占位在这里、在任何队列锁之外结束。
    fn inputs(messages: Vec<PendingInput>) -> Vec<Input> {
        messages.into_iter().map(PendingInput::into_input).collect()
    }

    /// 不论模式，取出 `queue` 中的所有消息，最早的在前，并结束它们的占位。
    fn drain(queues: &InputQueues, queue: Queue) -> Vec<Input> {
        inputs(InputQueues::take(queues.lane(queue)))
    }

    fn texts(messages: Vec<Input>) -> Vec<String> {
        messages
            .into_iter()
            .map(|message| match message {
                Input::User { text, .. } => text,
                other @ Input::Custom(_) => panic!("expected user messages, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn draining_takes_messages_oldest_first_and_empties_the_queue() {
        let queues = InputQueues::default();
        queues.steer("a");
        queues.steer("b");
        queues.follow_up("c");

        assert_eq!(texts(drain(&queues, Queue::Steering)), ["a", "b"]);
        assert!(drain(&queues, Queue::Steering).is_empty());
        assert_eq!(texts(drain(&queues, Queue::FollowUp)), ["c"]);
    }

    #[test]
    fn the_oldest_message_stays_queued_until_removed() {
        let queues = InputQueues::default();
        let a = queues.steer("a");
        let b = queues.steer("b");

        assert_eq!(queues.front(Queue::Steering), Some((a, "a".into())));
        assert_eq!(queues.front(Queue::Steering), Some((a, "a".into())));
        assert!(queues.remove(a));
        assert_eq!(queues.front(Queue::Steering), Some((b, "b".into())));
        assert!(!queues.has(Queue::FollowUp));
    }

    #[test]
    fn removing_takes_the_named_message_and_not_an_equal_one() {
        let queues = InputQueues::default();
        queues.steer("a");
        queues.steer("b");
        let later = queues.steer("a");
        let follow_up = queues.follow_up("a");

        assert!(queues.remove(later));
        assert_eq!(texts(drain(&queues, Queue::Steering)), ["a", "b"]);
        assert!(queues.remove(follow_up));
        assert!(!queues.has(Queue::FollowUp));
    }

    #[test]
    fn removing_a_message_again_leaves_newer_equal_input_queued() {
        let queues = InputQueues::default();
        let recording = queues.steer("a");
        queues.steer("a");
        // 循环记录第一条时，前端撤回了它。
        assert!(queues.remove(recording));

        assert!(!queues.remove(recording));

        assert_eq!(texts(drain(&queues, Queue::Steering)), ["a"]);
    }

    #[test]
    fn removing_after_a_drain_leaves_newer_input_queued() {
        let queues = InputQueues::default();
        let recording = queues.follow_up("a");
        // 循环记录 "a" 时，前端清空了队列，又排入了别的输入。
        drain(&queues, Queue::FollowUp);
        queues.follow_up("b");

        assert!(!queues.remove(recording));

        assert_eq!(texts(drain(&queues, Queue::FollowUp)), ["b"]);
    }

    #[test]
    fn custom_messages_and_entries_queue_beside_user_text() {
        let queues = InputQueues::default();
        let custom = CustomMessage {
            custom_type: CustomType::new("note").unwrap(),
            content: "remember".into(),
            display: false,
            details: None,
        };
        let state = CustomType::new("state").unwrap();
        queues.steer("a");
        queues.steer(Input::Custom(custom.clone()));
        queues.append_custom_entry(state.clone(), serde_json::json!({"n": 1}));

        assert_eq!(inputs(queues.take_all()), [Input::from("a"), Input::Custom(custom)]);
        assert_eq!(queues.pending_entries(), 1);
        assert_eq!(
            queues.take_entry(),
            Some(PendingEntry {
                custom_type: state,
                data: serde_json::json!({"n": 1})
            })
        );
        assert_eq!(queues.take_entry(), None);
    }

    /// 统计同类占位还有多少个存活的占位。
    struct Hold(Arc<AtomicUsize>);

    impl Hold {
        fn new(alive: &Arc<AtomicUsize>) -> Self {
            alive.fetch_add(1, Ordering::SeqCst);
            Self(Arc::clone(alive))
        }
    }

    impl Drop for Hold {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_hold_moves_with_its_input_and_ends_when_the_input_leaves_the_queues() {
        let alive = Arc::new(AtomicUsize::new(0));
        let queues = InputQueues::default();
        queues.steer(PendingInput::held("a", Hold::new(&alive)));
        queues.follow_up(PendingInput::held("b", Hold::new(&alive)));

        let taken = queues.take_all();
        assert_eq!(alive.load(Ordering::SeqCst), 2, "taking keeps the holds");
        let again: Vec<QueuedId> = taken.into_iter().map(|pending| queues.steer(pending)).collect();
        assert!(queues.remove(again[0]));
        assert_eq!(alive.load(Ordering::SeqCst), 1, "removed input lets go of its hold");
        assert!(queues.remove(again[1]));
        assert_eq!(alive.load(Ordering::SeqCst), 0);

        queues.steer(PendingInput::held("c", Hold::new(&alive)));
        assert_eq!(texts(drain(&queues, Queue::Steering)), ["c"]);
        assert_eq!(alive.load(Ordering::SeqCst), 0, "and input taken without it");
        queues.follow_up(PendingInput::held("d", Hold::new(&alive)));
        drop(queues);
        assert_eq!(alive.load(Ordering::SeqCst), 0, "and input dropped with the queues");
    }

    #[test]
    fn a_hold_taken_apart_from_its_input_lasts_as_long_as_the_host_keeps_it() {
        let alive = Arc::new(AtomicUsize::new(0));
        let (input, hold) = PendingInput::held("a", Hold::new(&alive)).into_parts();
        assert_eq!(input, Input::from("a"));
        assert_eq!(alive.load(Ordering::SeqCst), 1);
        assert!(hold.is_some_and(|hold| hold.is::<Hold>()));
        assert_eq!(alive.load(Ordering::SeqCst), 0);
        assert!(PendingInput::from("b").into_parts().1.is_none());
    }

    #[test]
    fn the_queue_mode_defaults_to_all_and_can_be_changed() {
        let queues = InputQueues::default();
        assert_eq!(queues.mode(), QueueMode::All);
        queues.set_mode(QueueMode::OneAtATime);
        assert_eq!(queues.mode(), QueueMode::OneAtATime);
    }
}
