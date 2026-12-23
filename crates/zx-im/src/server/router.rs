//! router：访问控制、每个对话一个 worker、对不服务的聊天的回复、触发开始的对话、
//! 早先进程留下的待处理消息，以及停机。

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::{Id, JoinError, JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use super::admission::{InputBudget, Limit};
use super::received::{Receipt, Receipts};
use super::trigger::Trigger;
use super::worker::{self, Command, Incoming, Retire, WorkerInput, WorkerSetup};
use super::{ServerEvent, SessionKey, Shared};
use crate::{
    Addressee, Backlog, ChatKind, Destination, ImChannel, ImError, Inbound, Inlet, MessageKey, MessageRef, Post,
    Received, SenderKind, ThreadId,
};

/// 在通道与 router 之间缓冲的入站事件，router 只负责转交。
const INBOUND_CAPACITY: usize = 64;
/// 为一个对话缓冲的输入，至少如此：人写得比对话接收输入慢，缓冲满了就丢弃消息并报告。
/// 收件箱还要能容纳最多允许待处理的消息数（`max_pending_messages`）：早先进程留下的 backlog
/// 会在对话接收任何一条之前一次性重放。
const INBOX_CAPACITY: usize = 32;
/// 对话的空闲通知，router 立即处理。
const RETIRE_CAPACITY: usize = 16;
/// 不占待处理输入份额的命令的最大长度：即使文本预算很小，命令也仍然可用，而长文本反正也不是命令。
const MAX_CONTROL_BYTES: usize = 64;

/// `platform` 上的 `message` 所属的对话：私聊，或群里的线程。直接发在群里的 @ 会在其下开一个线程；
/// 群里直接发的其他消息不属于任何对话，为 `None`。
fn conversation(platform: String, message: &Received) -> Option<SessionKey> {
    let thread = match (message.chat_kind, &message.at.thread) {
        (ChatKind::Direct, _) => None,
        (ChatKind::Group, Some(thread)) => Some(thread.clone()),
        (ChatKind::Group, None) if message.addressee == Addressee::Bot => Some(ThreadId(message.id.0.clone())),
        (ChatKind::Group, None) => return None,
    };
    Some(SessionKey {
        platform,
        chat: message.at.chat.clone(),
        thread,
    })
}

/// `text` 是否为对话的命令之一，命令不占待处理输入的份额。
fn is_control(text: &str) -> bool {
    text.len() <= MAX_CONTROL_BYTES && Command::parse(text).is_some()
}

struct WorkerHandle {
    sender: mpsc::Sender<WorkerInput>,
    budget: Arc<InputBudget>,
    /// 到目前为止交给 worker 的输入数，与 [`Retire::received`] 比较。
    forwarded: u64,
}

impl WorkerHandle {
    /// 把 `input` 交给 worker，并统计它接收的，因为退役握手需要每条输入都计数；不接受时是碰到的上限。
    fn forward(&mut self, mut input: WorkerInput) -> Result<(), Limit> {
        if let WorkerInput::Message(incoming) = &mut input
            && !is_control(&incoming.message.text)
        {
            let permit = self.budget.try_reserve(incoming.message.text.len());
            incoming.permit = Some(permit.ok_or(Limit::Pending)?);
        }
        self.sender.try_send(input).map_err(|_| Limit::Inbox)?;
        self.forwarded += 1;
        Ok(())
    }
}

/// 开启触发对话线程的那条消息。
struct Opening {
    trigger: Trigger,
    root: MessageRef,
}

/// router 由什么组成。
pub(super) struct RouterSetup {
    pub(super) channels: Channels,
    pub(super) shared: Arc<Shared>,
    pub(super) stop: CancellationToken,
    /// 替换早先进程留下的状态。
    pub(super) replacing: JoinHandle<()>,
    /// 制作每条消息在处理完之前携带的回执。
    pub(super) receipts: Receipts,
    /// 通道存放消息的地方。
    pub(super) backlog: Arc<dyn Backlog>,
    /// 宿主请求的触发。
    pub(super) triggered: mpsc::Receiver<Trigger>,
}

/// 服务端的通道，按平台名。
pub(super) type Channels = HashMap<String, Arc<dyn ImChannel>>;

/// 把通道收到的内容交给各对话的 worker，并结束它们。
pub(super) struct Router {
    channels: Channels,
    shared: Arc<Shared>,
    stop: CancellationToken,
    /// 通道收到的内容，连同它的平台。
    inbound: mpsc::Receiver<(String, Inbound)>,
    channel_tasks: JoinSet<(String, Result<(), ImError>)>,
    retire_to: mpsc::Sender<Retire>,
    retired: mpsc::Receiver<Retire>,
    workers: HashMap<SessionKey, WorkerHandle>,
    tasks: JoinSet<()>,
    /// `tasks` 中每个任务所属的对话，供任务失败时报告。
    conversations: HashMap<Id, SessionKey>,
    /// 对服务端不服务的聊天的回复。
    refusals: JoinSet<()>,
    /// 替换早先进程留下的状态。
    replacing: JoinHandle<()>,
    /// 制作每条消息在处理完之前携带的回执。
    receipts: Receipts,
    triggered: mpsc::Receiver<Trigger>,
    /// 开启触发对话线程的那些消息。
    openings: JoinSet<Option<Opening>>,
}

impl Router {
    /// 开始从 `setup` 的通道接收；在 [`replay`](Self::replay) 或 [`run`](Self::run)
    /// 之前不路由任何内容。
    pub(super) fn new(setup: RouterSetup) -> Self {
        let RouterSetup {
            channels,
            shared,
            stop,
            replacing,
            receipts,
            backlog,
            triggered,
        } = setup;
        let (events, inbound) = mpsc::channel(INBOUND_CAPACITY);
        let mut channel_tasks = JoinSet::new();
        for (platform, channel) in &channels {
            let inlet = Inlet::new(platform, events.clone(), Arc::clone(&backlog));
            let (platform, channel, stop) = (platform.clone(), Arc::clone(channel), stop.clone());
            channel_tasks.spawn(async move { (platform, channel.run(inlet, &stop).await) });
        }
        let (retire_to, retired) = mpsc::channel(RETIRE_CAPACITY);
        Self {
            channels,
            shared,
            stop,
            inbound,
            channel_tasks,
            retire_to,
            retired,
            workers: HashMap::new(),
            tasks: JoinSet::new(),
            conversations: HashMap::new(),
            refusals: JoinSet::new(),
            replacing,
            receipts,
            triggered,
            openings: JoinSet::new(),
        }
    }

    /// 一直路由到停机或某个通道失败，然后结束所有对话。
    pub(super) async fn run(mut self) -> Result<(), ImError> {
        let result = self.serve().await;
        self.shutdown().await;
        result
    }

    async fn serve(&mut self) -> Result<(), ImError> {
        loop {
            tokio::select! {
                () = self.stop.cancelled() => return Ok(()),
                Some((platform, event)) = self.inbound.recv() => self.route(platform, event),
                Some(trigger) = self.triggered.recv() => self.trigger(trigger),
                Some(opened) = self.openings.join_next() => self.opened(opened),
                Some(retire) = self.retired.recv() => self.retire(&retire),
                Some(ended) = self.channel_tasks.join_next() => self.channel_ended(ended)?,
                Some(ended) = self.tasks.join_next_with_id() => self.note_ended("conversation", ended),
                Some(ended) = self.refusals.join_next_with_id() => self.note_ended("reply", ended),
            }
        }
    }

    /// 某个通道的任务结束了：除非服务端正在停止，否则是错误。
    fn channel_ended(&self, ended: Result<(String, Result<(), ImError>), JoinError>) -> Result<(), ImError> {
        let (platform, result) =
            ended.map_err(|error| ImError::Transport(format!("a channel task failed: {error}")))?;
        result?;
        if self.stop.is_cancelled() {
            return Ok(());
        }
        Err(ImError::Transport(format!(
            "the {platform} channel stopped while the server was running"
        )))
    }

    /// 忘掉一个已结束的 `what` 类任务；失败会针对它的对话报告（如果有对话的话）。
    fn note_ended(&mut self, what: &str, ended: Result<(Id, ()), JoinError>) {
        let (id, failure) = match ended {
            Ok((id, ())) => (id, None),
            Err(error) => (error.id(), Some(error)),
        };
        let key = self.conversations.remove(&id);
        // 失败的 worker 不经退役握手就关闭了收件箱。
        self.workers.retain(|_, worker| !worker.sender.is_closed());
        if let Some(error) = failure {
            self.shared
                .failed(key.as_ref(), format!("a {what} task failed: {error}"));
        }
    }

    /// 路由 `platform` 上的 `event`：通道收到的，或早先的进程留在 backlog 中的。
    pub(super) fn route(&mut self, platform: String, event: Inbound) {
        if !self.channels.contains_key(&platform) {
            let error = format!("a message from {platform:?} stays in the backlog: no channel is named so");
            return self.shared.failed(None, error);
        }
        match event {
            Inbound::Message(mut message) => {
                // 机器人里只回答同伴，且只在它 @ 了本机器人时；机器人的其他话只是别人的谈话。
                if message.sender_kind == SenderKind::Bot
                    && (message.addressee != Addressee::Bot || !self.shared.is_peer(&platform, &message.sender.0))
                {
                    message.addressee = Addressee::Others;
                }
                // 消息在这里无论在哪儿结束都随它一起丢弃，这就算处理了它。
                let receipt = self.receipts.receipt(MessageKey::of(&platform, &message));
                let Some(key) = conversation(platform, &message) else {
                    return;
                };
                if self.shared.serves(&key.platform, &key.chat) {
                    self.message(&key, message, receipt);
                } else if message.addressee == Addressee::Bot {
                    // 只有发给机器人的消息才会听到它为什么得不到回答；群里其他的谈话与它无关。
                    self.reply(&key, self.shared.replies.unauthorized.clone());
                    let user = message.sender;
                    self.shared.sink.emit(&ServerEvent::Unauthorized { key, user });
                }
            }
            Inbound::Decision {
                at,
                user,
                approval,
                choice,
            } => {
                // 卡片发在对话发消息的地方：它的线程，或私聊本身。
                let key = SessionKey {
                    platform,
                    chat: at.chat,
                    thread: at.thread,
                };
                self.decision(&key, WorkerInput::Decision { user, approval, choice });
            }
        }
    }

    /// 把消息交给它的对话：发给机器人的，或机器人参与过、有会话的对话中的。
    fn message(&mut self, key: &SessionKey, message: Received, receipt: Receipt) {
        let addressee = message.addressee;
        // 机器人从未加入的线程里的谈话不算与它的对话。
        if addressee != Addressee::Bot && !self.workers.contains_key(key) && self.shared.session_of(key).is_none() {
            return;
        }
        if message.text.len() > self.shared.max_pending_bytes.get() && !is_control(&message.text) {
            return self.over_capacity(key, addressee, Limit::MessageBytes);
        }
        let incoming = Incoming {
            message,
            permit: None,
            receipt,
        };
        if let Err(limit) = self.deliver(key, WorkerInput::Message(Box::new(incoming))) {
            self.over_capacity(key, addressee, limit);
        }
    }

    /// 把 `input` 交给对话 `key` 的 worker，没有时启动一个；不接受时是碰到的上限。
    fn deliver(&mut self, key: &SessionKey, input: WorkerInput) -> Result<(), Limit> {
        let worker = match self.workers.get_mut(key) {
            Some(worker) if !worker.sender.is_closed() => worker,
            _ if self.tasks.len() >= self.shared.max_conversations.get() => return Err(Limit::Conversations),
            _ => {
                let worker = self.start_worker(key);
                self.workers.entry(key.clone()).insert_entry(worker).into_mut()
            }
        };
        worker.forward(input)
    }

    fn start_worker(&mut self, key: &SessionKey) -> WorkerHandle {
        let (sender, inbox) = mpsc::channel(INBOX_CAPACITY.max(self.shared.max_pending_messages.get()));
        let budget = Arc::new(InputBudget::new(
            self.shared.max_pending_messages,
            self.shared.max_pending_bytes,
        ));
        let task = self.tasks.spawn(worker::run(WorkerSetup {
            key: key.clone(),
            channel: Arc::clone(&self.channels[&key.platform]),
            shared: Arc::clone(&self.shared),
            inbox,
            budget: Arc::clone(&budget),
            retire_to: self.retire_to.clone(),
            stop: self.stop.clone(),
        }));
        self.conversations.insert(task.id(), key.clone());
        WorkerHandle {
            sender,
            budget,
            forwarded: 0,
        }
    }

    /// 把点击交给对话的 worker。没有 worker 就没有待决的审批：审批随运行结束，而 router
    /// 只结束空闲的对话；panic 的 worker 已带走了它的审批。
    fn decision(&mut self, key: &SessionKey, click: WorkerInput) {
        if let Some(worker) = self.workers.get_mut(key)
            && !worker.sender.is_closed()
            && worker.forward(click).is_err()
        {
            self.shared.failed(
                Some(key),
                "an approval click was dropped: the conversation's inbox is full".into(),
            );
        }
    }

    /// 在不拖住 router 的情况下开始 `trigger` 的对话：在其聊天里发出它的标题，
    /// 发出后（[`Self::opened`]）在这条消息开出的线程里提出它的提示词。对于没有通道服务的平台、
    /// 服务端不服务的聊天、超出 `max_conversations`，或那里当天用量已用完的触发，只报告，
    /// 不发任何东西。
    fn trigger(&mut self, trigger: Trigger) {
        let source = &trigger.source;
        let Some(channel) = self.channels.get(&trigger.platform).cloned() else {
            let error = format!(
                "a trigger of {source} names {:?}, which no channel serves",
                trigger.platform
            );
            return self.shared.failed(None, error);
        };
        if !self.shared.serves(&trigger.platform, &trigger.chat) {
            let error = format!("a trigger of {source} names chat {}, which is not served", trigger.chat);
            return self.shared.failed(None, error);
        }
        // 每次开启都成为一个对话。
        if self.tasks.len() + self.openings.len() >= self.shared.max_conversations.get() {
            let error = format!("a trigger of {source} was not started: max_conversations conversations are served");
            return self.shared.failed(None, error);
        }
        if self.shared.daily_limit_reached(&trigger.platform, &trigger.chat) {
            let error = format!("a trigger of {source} was not started: the day's usage limit is reached");
            return self.shared.failed(None, error);
        }
        let shared = Arc::clone(&self.shared);
        self.openings.spawn(async move {
            let to = Destination {
                chat: trigger.chat.clone(),
                thread: None,
            };
            let act = format!("open a thread in {} for {}", trigger.chat, trigger.source);
            let title = Post::Text(trigger.title.clone());
            // 失败已报告；丢弃这个触发。
            let root = shared.bounded(None, &act, channel.send(&to, &title)).await?;
            Some(Opening { trigger, root })
        });
    }

    /// 在触发的消息开出的线程里提出它的提示词：从此与其他对话无异。发送失败的已经报告。
    fn opened(&mut self, opened: Result<Option<Opening>, JoinError>) {
        let Opening { trigger, root } = match opened {
            Ok(Some(opening)) => opening,
            Ok(None) => return,
            Err(error) => {
                return self
                    .shared
                    .failed(None, format!("opening the thread of a trigger failed: {error}"));
            }
        };
        let Trigger {
            platform,
            chat,
            title: _,
            prompt,
            source,
        } = trigger;
        let key = SessionKey {
            platform,
            chat,
            thread: Some(ThreadId(root.id.0)),
        };
        self.shared.sink.emit(&ServerEvent::Triggered {
            key: key.clone(),
            source: source.clone(),
        });
        if let Err(limit) = self.deliver(&key, WorkerInput::Trigger { source, prompt }) {
            self.over_capacity(&key, Addressee::Bot, limit);
        }
    }

    /// 拒绝碰到 `limit` 的消息。每条都告诉运维人员，并说明是哪个上限；
    /// 对话只在消息是发给机器人时才得知，这样机器人从不在人与人的谈话中插话。
    fn over_capacity(&mut self, key: &SessionKey, addressee: Addressee, limit: Limit) {
        self.shared.failed(Some(key), limit.refusal().into());
        if addressee == Addressee::Bot {
            self.reply(key, self.shared.replies.overloaded.clone());
        }
    }

    /// 在不拖住 router 的情况下，在对话 `key` 中发出 `text`。
    fn reply(&mut self, key: &SessionKey, text: String) {
        // 拒绝回复也有上限，这样繁忙的平台不会让任务越积越多。
        if self.refusals.len() >= self.shared.max_conversations.get() {
            return;
        }
        let (shared, channel) = (Arc::clone(&self.shared), Arc::clone(&self.channels[&key.platform]));
        let to = key.destination();
        self.refusals.spawn(async move {
            let act = format!("answer in {}", to.chat);
            shared.bounded(None, &act, channel.send(&to, &Post::Text(text))).await;
        });
    }

    fn retire(&mut self, retire: &Retire) {
        // 计数相等说明 worker 已接收发给它的一切且不持有会话：没有了收件箱它就结束。
        // 否则有消息正在路上，worker 继续运行。
        if self
            .workers
            .get(&retire.key)
            .is_some_and(|worker| worker.forwarded == retire.received)
        {
            self.workers.remove(&retire.key);
        }
    }

    async fn shutdown(mut self) {
        self.stop.cancel();
        // 尚未开始的触发随停机丢失：宿主之后的触发立即失败，正在开启的线程也放弃。
        self.triggered.close();
        self.openings.shutdown().await;
        // 接收端关闭后，等待中的发送方会立即失败，所以没有 worker 能拖住停机。通道则改为读到结束。
        self.retired.close();
        // 停机期间通道转交的内容不再路由：每条消息留在 backlog 中等下次启动，
        // 点击会发现它的审批已结束。通道被取消后就不再发送，随后它们的任务丢弃发送端，
        // 从而结束这个循环；继续读取意味着期间没有通道会因缓冲满而等待。
        while self.inbound.recv().await.is_some() {}
        // 没有了收件箱，worker 在其运行停止、发完消息后结束。
        self.workers.clear();
        while let Some(ended) = self.tasks.join_next_with_id().await {
            self.note_ended("conversation", ended);
        }
        // 通道在连接关闭时可能报告错误；不管怎样服务端都在停止。
        while self.channel_tasks.join_next().await.is_some() {}
        while let Some(ended) = self.refusals.join_next_with_id().await {
            self.note_ended("reply", ended);
        }
        // 它在停机时放弃，而停机已在上面触发。
        if let Err(error) = self.replacing.await {
            self.shared.failed(
                None,
                format!("replacing the statuses an earlier process left failed: {error}"),
            );
        }
    }
}
