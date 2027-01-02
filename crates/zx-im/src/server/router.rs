//! router：访问控制、每个对话一个 worker、对不服务的聊天的回复、触发开始的对话、
//! 早先进程留下的待处理事件，以及停机。

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::{Id, JoinError, JoinSet};

use super::admission::{InputBudget, Limit};
use super::ongoing::{MAX_RESUMES, Ongoing};
use super::received::{Left, Receipt, Receipts};
use super::trigger::{Trigger, TriggerKind, TriggerPlace};
use super::worker::{self, Command, Incoming, Outlet, Retire, WorkerInput};
use super::{Channels, ServerEvent, SessionKey, Shared};
use crate::{
    Addressee, ChatId, ChatKind, Destination, EventKey, ImChannel, ImError, Inbound, Inlet, On, Received, SenderKind,
    ThreadId,
};

/// 在通道与 router 之间缓冲的入站事件，router 只负责转交。
const INBOUND_CAPACITY: usize = 64;
/// 为一个对话缓冲的输入，至少如此：人写得比对话接收输入慢，缓冲满了就丢弃消息并报告。
/// 收件箱还要能容纳最多允许待处理的消息数（`max_pending_messages`）：早先进程留下的 backlog
/// 会在对话接收任何一条之前一次性重放。
const INBOX_CAPACITY: usize = 32;
/// 对话的空闲通知，router 立即处理。
const RETIRE_CAPACITY: usize = 16;

/// `platform` 上的 `message` 所属的对话：私聊，或群里的线程。直接发在群里的 @ 会在其下开一个线程；
/// 群里直接发的其他消息不属于任何对话，为 `None`。
fn conversation(platform: String, message: &Received) -> Option<SessionKey> {
    let thread = match (message.chat_kind, &message.at.thread) {
        (ChatKind::Direct, _) => None,
        (ChatKind::Group, Some(thread)) => Some(thread.clone()),
        (ChatKind::Group, None) if message.addressee == Addressee::Bot => Some(ThreadId(message.id.0.clone())),
        (ChatKind::Group, None) => return None,
    };
    let chat = message.at.chat.clone();
    Some(SessionKey {
        platform,
        at: Destination { chat, thread },
    })
}

struct WorkerHandle {
    sender: mpsc::Sender<WorkerInput>,
    budget: InputBudget,
    /// 到目前为止交给 worker 的输入数，与 [`Retire::received`] 比较。
    forwarded: u64,
}

impl WorkerHandle {
    /// 把 `input` 交给 worker，并统计它接收的，因为退役握手需要每条输入都计数；不接受时是碰到的上限。
    fn forward(&mut self, mut input: WorkerInput) -> Result<(), Limit> {
        // 份额占满时命令仍然可用，所以写着命令的都不占。
        if let WorkerInput::Message(incoming) = &mut input
            && Command::parse(&incoming.message.text).is_none()
        {
            let permit = self.budget.try_reserve(incoming.message.text.len());
            incoming.permit = Some(permit.ok_or(Limit::Pending)?);
        }
        self.sender.try_send(input).map_err(|_| Limit::Inbox)?;
        self.forwarded += 1;
        Ok(())
    }
}

/// 把通道收到的内容交给各对话的 worker，并结束它们。
pub(super) struct Router {
    channels: Channels,
    shared: Arc<Shared>,
    /// 通道收到的内容，连同它的平台。
    inbound: mpsc::Receiver<(String, Inbound)>,
    /// 各通道的 [`ImChannel::run`](crate::ImChannel::run)：只在失败时结束。
    channel_tasks: JoinSet<ImError>,
    retire_to: mpsc::Sender<Retire>,
    retired: mpsc::Receiver<Retire>,
    workers: HashMap<SessionKey, WorkerHandle>,
    tasks: JoinSet<()>,
    /// `tasks` 中每个任务所属的对话，供任务失败时报告。
    conversations: HashMap<Id, SessionKey>,
    /// 不经对话的 worker 发出的回复：不服务的聊天、碰到的上限，以及放弃的工作。
    replies: JoinSet<()>,
    /// 制作每条消息在处理完之前携带的回执。
    receipts: Receipts,
    /// 宿主请求的触发。
    triggered: mpsc::Receiver<Trigger>,
    /// 开启触发对话线程的那些消息。
    openings: JoinSet<Option<Opened>>,
}

impl Router {
    /// 开始从 `channels` 接收；在 [`route`](Self::route) 或 [`run`](Self::run) 之前不路由任何内容。
    pub(super) fn new(
        channels: Channels,
        shared: Arc<Shared>,
        receipts: Receipts,
        triggered: mpsc::Receiver<Trigger>,
    ) -> Self {
        let (events, inbound) = mpsc::channel(INBOUND_CAPACITY);
        let mut channel_tasks = JoinSet::new();
        for (platform, channel) in &channels {
            let inlet = Inlet::new(platform, events.clone(), Arc::clone(&shared.config.backlog));
            let channel = Arc::clone(channel);
            channel_tasks.spawn(async move { channel.run(inlet).await });
        }
        let (retire_to, retired) = mpsc::channel(RETIRE_CAPACITY);
        Self {
            channels,
            shared,
            inbound,
            channel_tasks,
            retire_to,
            retired,
            workers: HashMap::new(),
            tasks: JoinSet::new(),
            conversations: HashMap::new(),
            replies: JoinSet::new(),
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
                () = self.shared.stop.cancelled() => return Ok(()),
                Some((platform, event)) = self.inbound.recv() => self.route(platform, event),
                Some(trigger) = self.triggered.recv() => {
                    let receipt = self.receipts.receipt(trigger.key());
                    self.begin(trigger, receipt);
                }
                Some(opened) = self.openings.join_next() => self.opened(opened),
                Some(retire) = self.retired.recv() => self.retire(&retire),
                Some(failed) = self.channel_tasks.join_next() => {
                    let panicked = |error| ImError::Transport(format!("a channel task failed: {error}"));
                    return Err(failed.unwrap_or_else(panicked));
                }
                Some(ended) = self.tasks.join_next_with_id() => self.note_ended("conversation", ended),
                Some(ended) = self.replies.join_next_with_id() => self.note_ended("reply", ended),
            }
        }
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

    /// 处理早先的进程留在 backlog 中的 `left`，各从停下的地方接着做。没做完的工作在前：
    /// 其余的像现在才到达一样，插进它或排在它后面。
    pub(super) fn resume(&mut self, left: Vec<Left>) {
        let (unfinished, events): (Vec<Left>, Vec<Left>) =
            left.into_iter().partition(|left| matches!(left, Left::Unfinished(_)));
        // worker 曾经 panic 的对话有两项：接着做后开始的那项。
        for left in unfinished.into_iter().rev().chain(events) {
            match left {
                Left::Unfinished(ongoing) => self.go_on(ongoing),
                Left::Message { platform, message } => self.route(platform, Inbound::Message(message)),
                // 线程已经开好的，`place` 是那个对话，不再开一个。
                Left::Trigger(trigger) => {
                    let receipt = self.receipts.receipt(trigger.key());
                    self.begin(trigger, receipt);
                }
            }
        }
    }

    /// 把没做完的工作 `ongoing` 交给它的对话接着做；不能再接着做的，报告给运维人员，
    /// 并在不拖住 router 的情况下在对话中说明。没有通道服务它的平台时留在 backlog 里。
    fn go_on(&mut self, ongoing: Ongoing) {
        let key = ongoing.conversation.clone();
        let Some(channel) = self.channels.get(&key.platform).map(Arc::clone) else {
            let error = "unfinished work stays in the backlog: no channel serves its platform";
            return self.shared.failed(Some(&key), error.into());
        };
        let refused = if self.workers.contains_key(&key) {
            Err("the conversation went on without it")
        } else if !ongoing.ended && ongoing.resumed >= MAX_RESUMES {
            Err("the service ended every time it was resumed")
        } else if !self.shared.config.access.serves(&key.chat()) {
            Err("its chat is no longer served")
        } else {
            let input = WorkerInput::Unfinished(Box::new(ongoing.clone()));
            self.deliver(&key, input).map_err(Limit::refusal)
        };
        if let Err(reason) = refused {
            self.shared
                .failed(Some(&key), format!("unfinished work was given up: {reason}"));
            let out = Outlet::new(key, channel, Arc::clone(&self.shared));
            self.replies.spawn(async move { out.give_up(ongoing).await });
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
                let receipt = self.receipts.receipt(EventKey::of(&platform, &message));
                let Some(key) = conversation(platform, &message) else {
                    return;
                };
                if self.shared.config.access.serves(&key.chat()) {
                    self.message(&key, message, receipt);
                } else if message.addressee == Addressee::Bot {
                    // 只有发给机器人的消息才会听到它为什么得不到回答；群里其他的谈话与它无关。
                    self.reply(&key, self.shared.config.replies.unauthorized.clone());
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
                let key = SessionKey { platform, at };
                self.click(&key, WorkerInput::Decision { user, approval, choice });
            }
            Inbound::Stop { at, work } => self.click(&SessionKey { platform, at }, WorkerInput::Stop(work)),
        }
    }

    /// 把消息交给它的对话：发给机器人的，或机器人参与过、有会话的对话中的。
    fn message(&mut self, key: &SessionKey, message: Received, receipt: Receipt) {
        let addressee = message.addressee;
        // 机器人从未加入的线程里的谈话不算与它的对话。
        if addressee != Addressee::Bot && !self.workers.contains_key(key) && self.shared.session_of(key).is_none() {
            return;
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
        if let Some(worker) = self.workers.get_mut(key)
            && !worker.sender.is_closed()
        {
            return worker.forward(input);
        }
        if self.tasks.len() >= self.shared.config.max_conversations.get() {
            return Err(Limit::Conversations);
        }
        let mut worker = self.start_worker(key);
        // 第一条输入就不接受时不留下 worker：没有了收件箱它随即结束，不占对话的名额。
        worker.forward(input)?;
        self.workers.insert(key.clone(), worker);
        Ok(())
    }

    fn start_worker(&mut self, key: &SessionKey) -> WorkerHandle {
        let (sender, inbox) = mpsc::channel(INBOX_CAPACITY.max(self.shared.config.max_pending_messages.get()));
        let budget = InputBudget::new(
            self.shared.config.max_pending_messages,
            self.shared.config.max_pending_bytes,
        );
        let channel = Arc::clone(&self.channels[&key.platform]);
        let out = Outlet::new(key.clone(), channel, Arc::clone(&self.shared));
        let task = self.tasks.spawn(worker::run(out, inbox, self.retire_to.clone()));
        self.conversations.insert(task.id(), key.clone());
        WorkerHandle {
            sender,
            budget,
            forwarded: 0,
        }
    }

    /// 把点击交给对话的 worker。没有 worker 就没有待决的审批，也没有可停的工作：它们随运行结束，而 router
    /// 只结束空闲的对话；panic 的 worker 已带走了它的审批。
    fn click(&mut self, key: &SessionKey, click: WorkerInput) {
        if let Some(worker) = self.workers.get_mut(key)
            && !worker.sender.is_closed()
            && worker.forward(click).is_err()
        {
            self.shared.failed(
                Some(key),
                "a click was dropped: the conversation's inbox is full".into(),
            );
        }
    }

    /// `chat` 所在平台的通道；没有通道服务这个平台，或服务端不服务这个聊天时，是 `source`
    /// 的触发为什么开始不了。
    fn channel_of(&self, chat: &On<ChatId>, source: &str) -> Result<Arc<dyn ImChannel>, String> {
        let platform = &chat.platform;
        let Some(channel) = self.channels.get(platform) else {
            return Err(format!(
                "a trigger of {source} names {platform:?}, which no channel serves"
            ));
        };
        if !self.shared.config.access.serves(chat) {
            return Err(format!(
                "a trigger of {source} names chat {}, which is not served",
                chat.id
            ));
        }
        Ok(Arc::clone(channel))
    }

    /// 开始 `trigger`：在已有的对话里直接提出它的提示词；要开新线程的，在不拖住 router 的情况下发出标题，
    /// 发出后（[`Self::opened`]）在那里提出。对于没有通道服务的平台、服务端不服务的聊天、
    /// 超出 `max_conversations`，或那里当天用量已用完的触发，只报告，不发任何东西，这也算处理了它。
    fn begin(&mut self, trigger: Trigger, receipt: Receipt) {
        let source = &trigger.source;
        let chat = trigger.place.chat();
        let channel = match self.channel_of(&chat, source) {
            Ok(channel) => channel,
            Err(error) => return self.shared.failed(None, error),
        };
        if self.shared.daily_limit_reached(&chat) {
            let error = format!("a trigger of {source} was not started: the day's usage limit is reached");
            self.shared.failed(None, error);
            // 说好会回来看的，有人在等。
            if let (TriggerKind::CheckBack, TriggerPlace::Conversation(key)) = (trigger.kind, &trigger.place) {
                self.reply(key, self.shared.config.replies.daily_limit.clone());
            }
            return;
        }
        if let TriggerPlace::Conversation(key) = &trigger.place {
            let key = key.clone();
            return self.ask(&key, trigger, receipt);
        }
        // 每个新线程都成为一个对话。
        if self.tasks.len() + self.openings.len() >= self.shared.config.max_conversations.get() {
            let error = format!("a trigger of {source} was not started: max_conversations conversations are served");
            return self.shared.failed(None, error);
        }
        self.openings
            .spawn(open(trigger, receipt, channel, Arc::clone(&self.shared)));
    }

    /// 线程刚为触发开出：在其中提出它的提示词。开不出的已经报告。
    fn opened(&mut self, opened: Result<Option<Opened>, JoinError>) {
        match opened {
            Ok(Some(Opened { key, trigger, receipt })) => self.ask(&key, trigger, receipt),
            Ok(None) => {}
            Err(error) => {
                self.shared
                    .failed(None, format!("opening the thread of a trigger failed: {error}"));
            }
        }
    }

    /// 在对话 `key` 里提出触发的提示词，并告知宿主。
    fn ask(&mut self, key: &SessionKey, trigger: Trigger, receipt: Receipt) {
        let source = trigger.source.clone();
        // 没有人在等反复做的事：做不成只告诉运维人员。
        let addressee = if trigger.kind == TriggerKind::Standing {
            Addressee::Nobody
        } else {
            Addressee::Bot
        };
        let input = WorkerInput::Trigger {
            trigger: Box::new(trigger),
            receipt,
        };
        match self.deliver(key, input) {
            Ok(()) => self.shared.sink.emit(&ServerEvent::Triggered {
                key: key.clone(),
                source,
            }),
            Err(limit) => self.over_capacity(key, addressee, limit),
        }
    }

    /// 拒绝碰到 `limit` 的消息。每条都告诉运维人员，并说明是哪个上限；
    /// 对话只在消息是发给机器人时才得知，这样机器人从不在人与人的谈话中插话。
    fn over_capacity(&mut self, key: &SessionKey, addressee: Addressee, limit: Limit) {
        self.shared.failed(Some(key), limit.refusal().into());
        if addressee == Addressee::Bot {
            self.reply(key, self.shared.config.replies.overloaded.clone());
        }
    }

    /// 在不拖住 router 的情况下，在对话 `key` 中发出 `text`。
    fn reply(&mut self, key: &SessionKey, text: String) {
        // 拒绝回复也有上限，这样繁忙的平台不会让任务越积越多。
        if self.replies.len() >= self.shared.config.max_conversations.get() {
            return;
        }
        let (shared, channel) = (Arc::clone(&self.shared), Arc::clone(&self.channels[&key.platform]));
        let to = key.at.clone();
        self.replies.spawn(async move {
            let act = format!("answer in {}", to.chat);
            shared.bounded(None, &act, channel.send(&to, &text)).await;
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
        self.shared.stop.cancel();
        // 宿主之后的触发立即失败；已存下而没有开始的留在 backlog 里等下次启动。正在开启的线程等它开完：
        // 中途放弃的话，标题可能已经发出却没有记下，下次启动会再开一个。每次调用都有时限。
        self.triggered.close();
        while self.openings.join_next().await.is_some() {}
        // 不再接收。已转交而没有路由的内容也不再处理：每条消息留在 backlog 中等下次启动，
        // 点击会发现它的审批已结束。
        self.channel_tasks.shutdown().await;
        // 接收端关闭后，等待中的发送方会立即失败，所以没有 worker 能拖住停机。
        self.retired.close();
        // 没有了收件箱，worker 在其运行停止、发完消息后结束。
        self.workers.clear();
        while let Some(ended) = self.tasks.join_next_with_id().await {
            self.note_ended("conversation", ended);
        }
        while let Some(ended) = self.replies.join_next_with_id().await {
            self.note_ended("reply", ended);
        }
    }
}

/// 为触发开出的线程，它的提示词接着在那里提出。
struct Opened {
    /// 线程所属的对话。
    key: SessionKey,
    trigger: Trigger,
    receipt: Receipt,
}

/// 为 `trigger` 发出标题开出线程，并在 backlog 中记下它：此后崩溃时，下次启动在那里接着问。
/// 标题发不出时过一会儿再试；几次都发不出时为 `None`，这个触发就此丢弃，停机时则随回执留在 backlog 里。
async fn open(
    mut trigger: Trigger,
    receipt: Receipt,
    channel: Arc<dyn ImChannel>,
    shared: Arc<Shared>,
) -> Option<Opened> {
    let (chat, title) = match trigger.place.clone() {
        TriggerPlace::NewThread { chat, title } => (chat, title),
        TriggerPlace::Conversation(key) => return Some(Opened { key, trigger, receipt }),
    };
    let act = format!("open a thread in {} for {}", chat.id, trigger.source);
    let to = Destination {
        chat: chat.id,
        thread: None,
    };
    let mut failures = 0;
    let root = loop {
        // 失败会报告。
        if let Some(root) = shared.bounded(None, &act, channel.send(&to, &title)).await {
            break root;
        }
        failures += 1;
        if !shared.again_after(failures).await {
            return None;
        }
    };
    let key = SessionKey {
        platform: chat.platform,
        at: root.thread(),
    };
    trigger.place = TriggerPlace::Conversation(key.clone());
    let event = trigger.key();
    let act = format!("note the thread of event {} in the backlog", event.event);
    let record = trigger.record();
    let amend = shared.config.backlog.amend(&event, &record);
    // 记不下时已报告，照常接着问。
    shared.bounded(None, &act, amend).await;
    Some(Opened { key, trigger, receipt })
}
