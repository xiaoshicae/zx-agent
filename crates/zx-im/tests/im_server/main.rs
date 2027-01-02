//! 使用内存通道与脚本化模型的 IM 服务器。本文件是测试框架：一个假通道、服务器保存的会话，
//! 以及一个可以对话的已启动服务器。测试在它的各个模块里，每个模块一个主题：
//! - `conversations`：消息属于哪个对话、何时得到回答
//! - `commands`：`/new`、`/cancel` 与 `/compact`
//! - `approvals`：审批卡片及其点击
//! - `runs`：运行与对话的上限、插话，以及等待中消息的上限
//! - `lifecycle`：空闲释放、停机、重启后回答的 backlog，以及自行关闭或打不开的会话
//! - `resume`：重启后接着做没做完的工作
//! - `images`：消息中的图片，为机器人要回答的消息下载
//! - `triggers`：服务器不经消息发起的对话
//! - `routines`：常驻任务到点时在它的对话里做，停机时错过的只补一次
//! - `standing`：反复做的事：没有新内容时不说话，接连失败只说一次，上一次没轮到时并入它
//! - `following`：机器人参与过的线程里没点名的话：由模型决定回不回，动手之前不显示任何东西
//! - `progress`：状态卡片：每走一步更新一次，结束时收起，上面的停止按钮
//! - `check_back`：约好再看一眼的事：有结果或做不成时说，还没有结果时不打扰
//! - `notes`：聊天的笔记，它的每个对话在运行前读到现在的样子
//! - `questions`：向人提问，选中的一项作为消息到来；失败的运行可以重试
//! - `chats`：聊天自己的设置：agent、审批人
//! - `daily`：一天的工作可用多少，所有聊天合计与单个聊天
//! - `access`：服务的聊天与审批人，在服务器运行中替换
//! - `delivery`：发不出的内容过一会儿再试，停机后由下次启动接着送
//! - `long_answers`：一条消息放不下的回答：拆成几条，太长时作为文件
//! - `peers`：可以互相 @ 的其他 agent：它们的消息何时得到回答、回答 @ 谁，以及往来的上限
//! - `worktrees`：每个对话自己的 git worktree：会话在哪里工作，过期后的删除与重建

mod access;
mod approvals;
mod chats;
mod check_back;
mod commands;
mod conversations;
mod daily;
mod delivery;
mod following;
#[path = "../common/git.rs"]
mod git;
mod images;
mod lifecycle;
mod long_answers;
mod notes;
mod peers;
mod progress;
mod questions;
mod resume;
mod routines;
mod runs;
mod standing;
mod triggers;
mod worktrees;

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{Message, StopReason, Usage};
use zx_app::builtin::policy::{Rule, RuleMatcher, RulePolicy};
use zx_core::Agent;
use zx_core::agent::{SessionParts, SessionSetup};
use zx_core::compaction::{Summarized, Summarizer, SummarySource};
use zx_core::events::{ApprovalResult, Event, EventKind, RunOutcome};
use zx_core::hooks::{Hook, HookContext, HookResult};
use zx_core::policy::{ApprovalMode, PolicyDecision};
use zx_core::tools::Tool;
use zx_core::transcript::{
    CompactionSummary, EntryKind, LoadedTranscript, MemoryStore, SummaryFact, Transcript, TranscriptHeader,
    TranscriptList, TranscriptQuery, TranscriptStore,
};
use zx_im::{
    Access, Addressee, ApprovalCard, ApprovalId, Attachment, Backlog, ChatConfig, ChatId, ChatKind, ChatUsage, Choice,
    DailyLimit, Destination, ErrorReport, EventKey, ImChannel, ImError, ImageRef, Inbound, Inlet, Kept, MemoryBacklog,
    MessageId, MessageRef, Notes, On, Peer, Picked, Received, Replies, Routines, RunEnd, RunRecord, Said, SenderKind,
    Server, ServerConfig, ServerEvent, ServerSink, SessionKey, ThreadId, Trigger, TriggerError, TriggerKind,
    TriggerPlace, Triggers, UsageStore, UserId, WorkCard, WorkId, WorkState, WorkStep,
};
use zx_testing::{EchoTool, WAIT, config, fast_retry, summarize, test_limits};

const PLATFORM: &str = "fake";
const CHAT: &str = "C1";
/// 与提问者的私聊。
const DIRECT: &str = "D1";
const ASKER: &str = "U-asker";
const APPROVER: &str = "U-approver";
const OTHER: &str = "U-other";

/// 服务器要求通道做的事。
#[derive(Debug, PartialEq)]
enum Sent {
    /// 发出的文本，成为消息 `posted`。
    Post {
        to: Destination,
        text: String,
        posted: MessageRef,
    },
    /// 发出的审批卡片，成为消息 `posted`。
    Card {
        to: Destination,
        id: ApprovalId,
        card: ApprovalCard,
        posted: MessageRef,
    },
    /// 工作卡片 `posted` 换成了 `card`；发出它时是一条 [`Post`](Self::Post)，写着它的标题。
    Work { posted: MessageRef, card: WorkCard },
    /// 删除了消息 `posted`。
    Deleted(MessageRef),
    /// 与 [`Post`](Self::Post) 一样发出，也出现在聊天本身。
    Announced { to: Destination, text: String },
    /// 发出的问题与它的选项。
    Asked {
        to: Destination,
        question: String,
        options: Vec<String>,
    },
    /// 提问卡片说明选了这一项。
    Settled(String),
    /// 卡片 `posted` 换成了审批的结局。
    Closed {
        posted: MessageRef,
        card: ApprovalCard,
        user: Option<UserId>,
        result: ApprovalResult,
    },
    /// 发出的文件。
    File { to: Destination, file: Attachment },
    /// @ 了 `user` 的消息。
    Mention {
        to: Destination,
        user: UserId,
        text: String,
    },
}

/// 平台如何应答一次更新，包括关闭卡片；无论如何都记下这次更新。
#[derive(Clone, Default)]
enum Updates {
    #[default]
    Done,
    Refused,
    /// 从不应答。
    Hang,
    /// 测试取消该 token 时应答，此后立即应答。
    Held(CancellationToken),
}

impl Updates {
    async fn answer(&self) -> Result<(), ImError> {
        match self {
            Self::Done => Ok(()),
            Self::Refused => Err(ImError::Transport("update refused".into())),
            Self::Hang => std::future::pending().await,
            Self::Held(release) => {
                release.cancelled().await;
                Ok(())
            }
        }
    }
}

/// 像平台的通道那样投递 `event`，以 `acknowledge` 向平台确认。
async fn deliver(inlet: &Inlet, event: Inbound, acknowledge: impl Future<Output = ()>) {
    let on_error: ErrorReport = Arc::new(|error: &ImError| panic!("{error}"));
    let acknowledge = async {
        acknowledge.await;
        Ok::<(), Infallible>(())
    };
    inlet.deliver(vec![event], &on_error, acknowledge).await.unwrap();
}

/// 内存中的平台：测试注入收到的事件，并读取服务器发出的内容。
struct FakeChannel {
    name: &'static str,
    events: Mutex<Option<mpsc::Receiver<Inbound>>>,
    /// 有关口时，挡住每次投递的确认。
    acknowledge_gate: Option<Arc<Gate>>,
    sent: mpsc::UnboundedSender<Sent>,
    /// 它表示收到了的消息，与发出的内容分开，因为两者互不等待。
    acknowledged: mpsc::UnboundedSender<MessageRef>,
    next: AtomicUsize,
    fail: Option<String>,
    updates: Updates,
    /// 平台拒绝发出的一段文本、一个文件的名字，或一张卡片的工具；无论如何都记下这次发送。
    refused: Option<String>,
    /// 还要拒绝几次，之后照常收下。
    refusals: Mutex<usize>,
    /// 平台收下发出的内容要多久；没有时立即收下。
    pace: Option<Duration>,
    talks_to_bots: bool,
    /// 每个线程在机器人被 @ 之前已有的内容。
    history: Vec<Said>,
    /// 有关口时，挡住每次读取线程历史。
    history_gate: Option<Arc<Gate>>,
    /// 聊天本身在其中每次 @ 之前已有的内容。
    chat: Vec<Said>,
    /// 用户的名字；其他用户没有名字。
    names: HashMap<String, String>,
    /// 平台保存的图片，按 key 索引，或平台给不出图片的原因。
    images: HashMap<String, Result<Vec<u8>, String>>,
    /// 有关口时，挡住平台的两种调用：取图片与发文本。
    platform_gate: Option<Arc<Gate>>,
    /// 最近一张工作卡片所说的工作，与测试共用。
    last_work: Arc<Mutex<Option<WorkId>>>,
    /// 平台能删除消息。
    deletes: bool,
}

impl FakeChannel {
    /// 发到 `to` 的下一条消息。
    fn next_message(&self, to: &Destination) -> MessageRef {
        let number = self.next.fetch_add(1, Ordering::SeqCst);
        MessageRef {
            at: to.clone(),
            id: MessageId(format!("out{number}")),
        }
    }

    /// 平台对发出 `what` 的应答：一段文本、一个文件的名字，或一张卡片的工具，`kind` 说明是哪一种。
    async fn take_in(&self, kind: &str, what: &str) -> Result<(), ImError> {
        if let Some(pace) = self.pace {
            tokio::time::sleep(pace).await;
        }
        let mut refusals = self.refusals.lock().unwrap();
        if self.refused.as_deref() == Some(what) && *refusals > 0 {
            *refusals -= 1;
            return Err(ImError::Transport(format!("{kind} refused")));
        }
        Ok(())
    }
}

#[async_trait]
impl ImChannel for FakeChannel {
    async fn image(&self, _message: &MessageRef, image: &ImageRef, max_bytes: usize) -> Result<Vec<u8>, ImError> {
        if let Some(gate) = &self.platform_gate {
            gate.pass().await;
        }
        match self.images.get(&image.key) {
            Some(Ok(bytes)) if bytes.len() > max_bytes => {
                Err(ImError::Transport(format!("the file is larger than {max_bytes} bytes")))
            }
            Some(Ok(bytes)) => Ok(bytes.clone()),
            Some(Err(why)) => Err(ImError::Transport(why.clone())),
            None => Err(ImError::Transport(format!("no image {}", image.key))),
        }
    }

    async fn history(&self, mention: &MessageRef, _limit: usize) -> Result<Vec<Said>, ImError> {
        let said = if mention.at.thread.is_none() {
            &self.chat
        } else {
            if let Some(gate) = &self.history_gate {
                gate.pass().await;
            }
            &self.history
        };
        // `mention` 之前的，与各平台一样。
        Ok(said.iter().take_while(|said| said.id != mention.id).cloned().collect())
    }

    async fn display_name(&self, user: &UserId) -> Result<Option<String>, ImError> {
        Ok(self.names.get(&user.0).cloned())
    }

    async fn acknowledge(&self, message: &MessageRef) -> Result<(), ImError> {
        if let Some(pace) = self.pace {
            tokio::time::sleep(pace).await;
        }
        self.acknowledged.send(message.clone()).unwrap();
        assert!(self.refused.as_ref() != Some(&message.id.0), "a bug in the platform");
        Ok(())
    }

    fn platform(&self) -> &str {
        self.name
    }

    async fn run(&self, inlet: Inlet) -> ImError {
        if let Some(error) = &self.fail {
            return ImError::Config(error.clone());
        }
        let mut events = self.events.lock().unwrap().take().expect("run is called once");
        while let Some(event) = events.recv().await {
            let acknowledge = async {
                if let Some(gate) = &self.acknowledge_gate {
                    gate.pass().await;
                }
            };
            deliver(&inlet, event, acknowledge).await;
        }
        // 测试不再注入：等服务器停机。
        std::future::pending().await
    }

    async fn send(&self, to: &Destination, text: &str) -> Result<MessageRef, ImError> {
        let posted = self.next_message(to);
        self.sent
            .send(Sent::Post {
                to: to.clone(),
                text: text.into(),
                posted: posted.clone(),
            })
            .unwrap();
        if let Some(gate) = &self.platform_gate {
            gate.pass().await;
        }
        self.take_in("post", text).await?;
        Ok(posted)
    }

    async fn announce(&self, to: &Destination, text: &str) -> Result<MessageRef, ImError> {
        let announced = Sent::Announced {
            to: to.clone(),
            text: text.into(),
        };
        self.sent.send(announced).unwrap();
        self.take_in("post", text).await?;
        Ok(self.next_message(to))
    }

    async fn ask(&self, to: &Destination, question: &str, options: &[String]) -> Result<(), ImError> {
        let asked = Sent::Asked {
            to: to.clone(),
            question: question.into(),
            options: options.to_vec(),
        };
        self.sent.send(asked).unwrap();
        self.take_in("question", question).await
    }

    async fn settle(&self, pick: &Received) -> Result<(), ImError> {
        self.sent.send(Sent::Settled(pick.text.clone())).unwrap();
        self.updates.answer().await
    }

    async fn update(&self, _posted: &MessageRef, _text: &str) -> Result<(), ImError> {
        unreachable!("the server changes its cards, and no other message")
    }

    async fn show_work(&self, to: &Destination, id: &WorkId, card: &WorkCard) -> Result<MessageRef, ImError> {
        assert_eq!((card.state, card.steps.len()), (WorkState::Running, 0));
        *self.last_work.lock().unwrap() = Some(id.clone());
        self.send(to, &card.title).await
    }

    async fn update_work(&self, posted: &MessageRef, _id: &WorkId, card: &WorkCard) -> Result<(), ImError> {
        self.sent
            .send(Sent::Work {
                posted: posted.clone(),
                card: card.clone(),
            })
            .unwrap();
        self.updates.answer().await
    }

    async fn delete(&self, posted: &MessageRef) -> Result<bool, ImError> {
        self.sent.send(Sent::Deleted(posted.clone())).unwrap();
        self.updates.answer().await?;
        Ok(self.deletes)
    }

    async fn send_card(&self, to: &Destination, id: &ApprovalId, card: &ApprovalCard) -> Result<MessageRef, ImError> {
        let posted = self.next_message(to);
        self.sent
            .send(Sent::Card {
                to: to.clone(),
                id: id.clone(),
                card: card.clone(),
                posted: posted.clone(),
            })
            .unwrap();
        self.take_in("card", &card.tool).await?;
        Ok(posted)
    }

    async fn close_card(
        &self,
        posted: &MessageRef,
        card: &ApprovalCard,
        user: Option<&UserId>,
        result: ApprovalResult,
    ) -> Result<(), ImError> {
        self.sent
            .send(Sent::Closed {
                posted: posted.clone(),
                card: card.clone(),
                user: user.cloned(),
                result,
            })
            .unwrap();
        self.updates.answer().await
    }

    async fn send_file(&self, to: &Destination, file: &Attachment) -> Result<(), ImError> {
        self.sent
            .send(Sent::File {
                to: to.clone(),
                file: file.clone(),
            })
            .unwrap();
        self.take_in("file", &file.name).await
    }

    fn talks_to_bots(&self) -> bool {
        self.talks_to_bots
    }

    async fn mention(&self, to: &Destination, user: &UserId, text: &str) -> Result<(), ImError> {
        self.sent
            .send(Sent::Mention {
                to: to.clone(),
                user: user.clone(),
                text: text.into(),
            })
            .unwrap();
        self.take_in("mention", text).await
    }
}

/// 记下用量之前在关口处等待的用量存储。
struct SlowUsage(Arc<Gate>);

#[async_trait]
impl UsageStore for SlowUsage {
    async fn day(&self, _day: u64) -> Result<Vec<ChatUsage>, String> {
        Ok(Vec::new())
    }

    async fn add(&self, _day: u64, _used: &ChatUsage) -> Result<(), String> {
        self.0.pass().await;
        Ok(())
    }
}

/// 启用后挡住到达它的东西，直到放行：线程 `slow-thread` 的会话设置、线程历史的读取、
/// 投递的确认，或已得到回答的运行。
struct Gate {
    armed: AtomicBool,
    entered: tokio::sync::Notify,
    release: CancellationToken,
}

impl Gate {
    fn new() -> Arc<Self> {
        let gate = Self::disarmed();
        gate.arm();
        gate
    }

    /// 启用之前放行一切的关口。
    fn disarmed() -> Arc<Self> {
        Arc::new(Self {
            armed: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            release: CancellationToken::new(),
        })
    }

    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// 等到有什么被挡在这里；没有按时到来时测试失败。
    async fn reached(&self) {
        tokio::time::timeout(WAIT, self.entered.notified())
            .await
            .expect("nothing came to the gate in time");
    }

    /// 已启用时在这里等，直到放行。
    async fn pass(&self) {
        if self.armed.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.cancelled().await;
        }
    }
}

/// 在关口处等待、然后给出摘要的摘要器，摘要引用它读到的第一条记录。
struct Held(Arc<Gate>);

#[async_trait]
impl Summarizer for Held {
    fn name(&self) -> &str {
        "held"
    }

    async fn summarize(&self, source: &SummarySource<'_>) -> Result<Summarized, String> {
        self.0.pass().await;
        Ok(Summarized {
            summary: CompactionSummary {
                facts: vec![SummaryFact {
                    text: "Old observation".into(),
                    source_entry_ids: vec![source.records[0].entry_id.clone()],
                }],
                inferences: Vec::new(),
                plans: Vec::new(),
            },
            usage: Usage::default(),
        })
    }
}

/// 模型完成一个回答后、运行查看插话之前，把运行挡在关口处：其间发来的消息排在这个回答之后。
struct HeldAnswer(Arc<Gate>);

#[async_trait]
impl Hook for HeldAnswer {
    async fn on_event(&self, event: &Event, _ctx: &HookContext) -> HookResult<()> {
        if let EventKind::MessageEnd {
            message: Message::Assistant(answer),
            ..
        } = &event.event
            && answer.stop_reason == StopReason::Stop
        {
            self.0.pass().await;
        }
        Ok(())
    }
}

/// 把运行挡在关口处，提示词还没写进会话。
struct HeldPrompt(Arc<Gate>);

#[async_trait]
impl Hook for HeldPrompt {
    async fn on_input(&self, text: String, _ctx: &HookContext) -> HookResult<String> {
        self.0.pass().await;
        Ok(text)
    }
}

/// 测试对服务器打开的会话所知道的东西：脚本化模型、`echo` 工具、把会话存在内存中的存储、
/// 会话设置了几次，以及服务器读了几次存储的头部或列出了几次会话。它是 agent
/// 的会话设置（有理由时拒绝所有会话，并且可以挡在关口处），也是它的存储（统计收到的请求；
/// 被告知要忘掉的会话不再保留，就像会话文件被删除时那样）。
struct Sessions {
    provider: Arc<FauxProvider>,
    echo: Arc<EchoTool>,
    store: Arc<MemoryStore>,
    opened: AtomicUsize,
    indexed: AtomicUsize,
    listed: AtomicUsize,
    fail: Option<String>,
    setup_gate: Option<Arc<Gate>>,
    /// 写入一条不由机器人回答的消息之前等待的地方。
    record_gate: Option<Arc<Gate>>,
    forgotten: Mutex<HashSet<String>>,
}

impl Sessions {
    /// 让存储丢掉会话 `id`。
    fn forget(&self, id: &str) {
        self.forgotten.lock().unwrap().insert(id.to_string());
    }

    fn is_forgotten(&self, id: &str) -> bool {
        self.forgotten.lock().unwrap().contains(id)
    }

    /// 对话各会话的 ID，最近活动的在前。
    async fn of(&self, key: &SessionKey) -> Result<Vec<String>, String> {
        let query = TranscriptQuery {
            labels: key.labels(),
            ..TranscriptQuery::default()
        };
        let list = self.store.list(&query).await.map_err(|error| format!("{error:#}"))?;
        Ok(list.transcripts.into_iter().map(|listed| listed.id).collect())
    }

    /// 每个对话的 agent：它的 `echo` 工具要求审批，审批等待 `approval_timeout`；其他一切都放行，包括
    /// `mention`：结果的 `details` 由调用给出，像 @ 了一个同伴的工具那样。
    /// 摘要原样保留对话内容最近的 `keep_recent_bytes`，没有给数值时用 agent 的默认值；有
    /// `summary_gate` 时由在那里等待的摘要器生成，而不是由模型生成。
    fn agent(
        self: &Arc<Self>,
        approval_timeout: Duration,
        keep_recent_bytes: Option<usize>,
        summary_gate: Option<Arc<Gate>>,
        hooks: Vec<(&str, Arc<dyn Hook>)>,
    ) -> Agent {
        let tools: Vec<Arc<dyn Tool>> = vec![self.echo.clone(), Arc::new(EchoTool::new("mention"))];
        let mut config = config(self.provider.clone(), tools);
        if let Some(bytes) = keep_recent_bytes {
            config.compaction.keep_recent_bytes = bytes;
        }
        if let Some(gate) = summary_gate {
            config.summarizer = Some(Arc::new(Held(gate)));
        }
        for (name, hook) in hooks {
            config.hooks.push(name, hook);
        }
        config.approval_mode = ApprovalMode::Wait(approval_timeout);
        config.policies.push(
            "echo_approval",
            Arc::new(RulePolicy::new(vec![
                Rule {
                    matcher: RuleMatcher::Tool("echo".into()),
                    decision: PolicyDecision::Ask("echo needs approval".into()),
                },
                Rule {
                    matcher: RuleMatcher::Any,
                    decision: PolicyDecision::Allow,
                },
            ])),
        );
        config.retry = fast_retry(0);
        config.limits = test_limits();
        config.store = self.clone();
        config.session_setup = Some(self.clone());
        Agent::new(config).unwrap()
    }
}

#[async_trait]
impl SessionSetup for Sessions {
    async fn setup(&self, header: &TranscriptHeader) -> anyhow::Result<SessionParts> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        if header.labels.values().any(|value| value == "slow-thread")
            && let Some(gate) = &self.setup_gate
        {
            gate.pass().await;
        }
        match &self.fail {
            Some(reason) => Err(anyhow::anyhow!("{reason}")),
            None => Ok(SessionParts::default()),
        }
    }
}

#[async_trait]
impl TranscriptStore for Sessions {
    async fn create(&self, header: &TranscriptHeader) -> anyhow::Result<()> {
        self.store.create(header).await
    }

    async fn open(&self, id: &str) -> anyhow::Result<LoadedTranscript> {
        anyhow::ensure!(!self.is_forgotten(id), "no session {id}");
        self.store.open(id).await
    }

    async fn append(&self, id: &str, seq: u64, json: &str) -> anyhow::Result<()> {
        if let Some(gate) = &self.record_gate
            && json.contains(r#""type":"custom_message""#)
        {
            gate.pass().await;
        }
        self.store.append(id, seq, json).await
    }

    fn close(&self, id: &str) {
        self.store.close(id);
    }

    async fn read(&self, id: &str) -> anyhow::Result<LoadedTranscript> {
        self.store.read(id).await
    }

    async fn headers(&self, query: &TranscriptQuery) -> anyhow::Result<Vec<TranscriptHeader>> {
        self.indexed.fetch_add(1, Ordering::SeqCst);
        let mut headers = self.store.headers(query).await?;
        headers.retain(|header| !self.is_forgotten(&header.id));
        Ok(headers)
    }

    async fn list(&self, query: &TranscriptQuery) -> anyhow::Result<TranscriptList> {
        self.listed.fetch_add(1, Ordering::SeqCst);
        self.store.list(query).await
    }
}

/// 交给测试的服务器事件：运行记录单独存放，因为每次运行都有一条。
struct Events {
    events: mpsc::UnboundedSender<ServerEvent>,
    ran: mpsc::UnboundedSender<RunRecord>,
}

impl ServerSink for Events {
    fn emit(&self, event: &ServerEvent) {
        // 测试可能已经不再读取。
        match event {
            ServerEvent::Ran(record) => self.ran.send(record.clone()).ok(),
            other => self.events.send(other.clone()).ok(),
        };
    }
}

/// 用于没有测试读取其事件的服务器的 sink。
struct NullServerSink;

impl ServerSink for NullServerSink {
    fn emit(&self, _event: &ServerEvent) {}
}

struct Setup {
    steps: Vec<FauxStep>,
    config: ServerConfig,
    approval_timeout: Duration,
    fail_open: Option<String>,
    setup_gate: Option<Arc<Gate>>,
    record_gate: Option<Arc<Gate>>,
    history_gate: Option<Arc<Gate>>,
    /// 会话存在哪里：没有给出时用新的存储，给出时用先前服务器留下的那个。
    store: Option<Arc<MemoryStore>>,
    /// 消息在处理完之前存在哪里，包括先前服务器留下的那个。
    backlog: Arc<MemoryBacklog>,
    fail_channel: Option<String>,
    acknowledge_gate: Option<Arc<Gate>>,
    updates: Updates,
    /// 通道拒绝发出的一段文本、一个文件的名字，或一张卡片的工具；是一条消息的 ID 时，确认它会 panic。
    refused: Option<String>,
    /// 通道拒绝它几次，之后照常收下；默认一直拒绝。
    refusals: usize,
    /// 通道收下发出的内容要多久。
    pace: Option<Duration>,
    /// 通道与其他机器人往来。
    talks_to_bots: bool,
    history: Vec<Said>,
    chat: Vec<Said>,
    names: HashMap<String, String>,
    /// 通道给出的图片，按 key 索引。
    images: HashMap<String, Result<Vec<u8>, String>>,
    platform_gate: Option<Arc<Gate>>,
    /// 平台能删除消息。
    deletes: bool,
    /// `/compact` 原样保留多少最近的对话内容；没有时用 agent 的默认值。
    keep_recent_bytes: Option<usize>,
    /// 宿主的摘要器在摘要之前等待的地方；没有时由模型摘要。
    summary_gate: Option<Arc<Gate>>,
    /// 模型完成一个回答后、运行查看插话之前等待的地方。
    answer_gate: Option<Arc<Gate>>,
    /// 运行开始后、提示词写进会话之前等待的地方。
    prompt_gate: Option<Arc<Gate>>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            steps: Vec::new(),
            config: ServerConfig {
                access: Access::new(
                    vec![
                        On::new(PLATFORM, ChatId(CHAT.into())),
                        On::new(PLATFORM, ChatId(DIRECT.into())),
                    ],
                    vec![On::new(PLATFORM, UserId(APPROVER.into()))],
                ),
                ..ServerConfig::default()
            },
            approval_timeout: WAIT,
            fail_open: None,
            setup_gate: None,
            record_gate: None,
            history_gate: None,
            store: None,
            backlog: Arc::default(),
            fail_channel: None,
            acknowledge_gate: None,
            updates: Updates::default(),
            refused: None,
            refusals: usize::MAX,
            pace: None,
            talks_to_bots: true,
            history: Vec::new(),
            chat: Vec::new(),
            names: HashMap::new(),
            images: HashMap::new(),
            platform_gate: None,
            deletes: true,
            keep_recent_bytes: None,
            summary_gate: None,
            answer_gate: None,
            prompt_gate: None,
        }
    }
}

struct Harness {
    inject: mpsc::Sender<Inbound>,
    sent: mpsc::UnboundedReceiver<Sent>,
    acknowledged: mpsc::UnboundedReceiver<MessageRef>,
    events: mpsc::UnboundedReceiver<ServerEvent>,
    /// 已结束的运行的记录，与其他事件分开。
    ran: mpsc::UnboundedReceiver<RunRecord>,
    cancel: CancellationToken,
    server: JoinHandle<Result<(), ImError>>,
    sessions: Arc<Sessions>,
    agent: Agent,
    replies: Replies,
    backlog: Arc<MemoryBacklog>,
    /// 最近一张工作卡片所说的工作。
    last_work: Arc<Mutex<Option<WorkId>>>,
    /// 测试在这里请服务器不经消息发起对话。
    triggers: Triggers,
    /// 测试在这里替换服务的聊天与审批人。
    access: Access,
}

/// 模型依次以 `steps` 作答、其余取默认值的服务器。
fn answering(steps: Vec<FauxStep>) -> Setup {
    Setup {
        steps,
        ..Setup::default()
    }
}

fn start(setup: Setup) -> Harness {
    start_after(setup, |_| {})
}

/// `before_run` 拿到名单处理之后，启动 `setup` 描述的服务器：
/// 这对应宿主在构建服务器与运行它之间所做的事，例如等待轮到自己时的一次重载。
fn start_after(setup: Setup, before_run: impl FnOnce(&Access)) -> Harness {
    let sessions = Arc::new(Sessions {
        provider: Arc::new(FauxProvider::new(setup.steps)),
        echo: Arc::new(EchoTool::new("echo")),
        store: setup.store.unwrap_or_default(),
        opened: AtomicUsize::new(0),
        indexed: AtomicUsize::new(0),
        listed: AtomicUsize::new(0),
        fail: setup.fail_open,
        setup_gate: setup.setup_gate,
        record_gate: setup.record_gate,
        forgotten: Mutex::default(),
    });
    let agent = sessions.agent(
        setup.approval_timeout,
        setup.keep_recent_bytes,
        setup.summary_gate,
        held(setup.answer_gate, setup.prompt_gate),
    );
    let (inject, events_in) = mpsc::channel(16);
    let (sent_to, sent) = mpsc::unbounded_channel();
    let (acknowledged_to, acknowledged) = mpsc::unbounded_channel();
    let last_work = Arc::default();
    let channel: Arc<dyn ImChannel> = Arc::new(FakeChannel {
        name: PLATFORM,
        events: Mutex::new(Some(events_in)),
        acknowledge_gate: setup.acknowledge_gate,
        sent: sent_to,
        acknowledged: acknowledged_to,
        next: AtomicUsize::new(0),
        fail: setup.fail_channel,
        updates: setup.updates,
        refused: setup.refused,
        refusals: Mutex::new(setup.refusals),
        pace: setup.pace,
        talks_to_bots: setup.talks_to_bots,
        history: setup.history,
        history_gate: setup.history_gate,
        chat: setup.chat,
        names: setup.names,
        images: setup.images,
        platform_gate: setup.platform_gate,
        last_work: Arc::clone(&last_work),
        deletes: setup.deletes,
    });
    let (events_to, events) = mpsc::unbounded_channel();
    let (ran_to, ran) = mpsc::unbounded_channel();
    let backlog = setup.backlog;
    let config = ServerConfig {
        backlog: backlog.clone(),
        ..setup.config
    };
    let replies = config.replies.clone();
    let access = config.access.clone();
    let sink = Arc::new(Events {
        events: events_to,
        ran: ran_to,
    });
    let server = Server::new(config, agent.clone(), sink).unwrap();
    let triggers = server.triggers();
    before_run(&access);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let server = tokio::spawn(async move { server.run(vec![channel], &stop).await });
    Harness {
        inject,
        sent,
        acknowledged,
        events,
        ran,
        cancel,
        server,
        sessions,
        agent,
        replies,
        backlog,
        last_work,
        triggers,
        access,
    }
}

/// 让回答停在 `answer`、让提示词停在 `prompt` 的钩子；没有的不停。
fn held(answer: Option<Arc<Gate>>, prompt: Option<Arc<Gate>>) -> Vec<(&'static str, Arc<dyn Hook>)> {
    let answer = answer.map(|gate| ("held_answer", Arc::new(HeldAnswer(gate)) as Arc<dyn Hook>));
    let prompt = prompt.map(|gate| ("held_prompt", Arc::new(HeldPrompt(gate)) as Arc<dyn Hook>));
    answer.into_iter().chain(prompt).collect()
}

/// 服务器不能用 `config` 创建的原因。
fn refused_config(config: ServerConfig) -> String {
    let provider = Arc::new(FauxProvider::new(Vec::new()));
    let agent = Agent::new(zx_testing::config(provider, Vec::new())).unwrap();
    match Server::new(config, agent, Arc::new(NullServerSink)) {
        Err(ImError::Config(error)) => error,
        Err(error) => panic!("expected a configuration error, got {error:?}"),
        Ok(_) => panic!("a server was made"),
    }
}

fn thread(root: &str) -> Destination {
    Destination {
        chat: ChatId(CHAT.into()),
        thread: Some(ThreadId(root.into())),
    }
}

/// 模型读到的、没点名的一句话：`said` 后面是怎样处理它的说明。
fn unnamed(said: &str) -> String {
    format!(
        "user:{said}\n[This names nobody. If people are talking to each other, or it needs no answer, such as thanks, \
         answer with exactly NOTHING_NEW, and nothing is posted. If it is a question or a request you can help with, \
         answer it.]"
    )
}

/// 与提问者的私聊。
fn direct() -> Destination {
    Destination {
        chat: ChatId(DIRECT.into()),
        thread: None,
    }
}

/// 提问者在群 `chat` 中 @ 机器人的消息；直接发在群里（不在线程中）时 `thread` 为 `None`。
fn message(chat: &str, id: &str, thread: Option<&str>, text: &str) -> Inbound {
    group_message(chat, id, thread, ASKER, Addressee::Bot, text)
}

fn group_message(
    chat: &str,
    id: &str,
    thread: Option<&str>,
    sender: &str,
    addressee: Addressee,
    text: &str,
) -> Inbound {
    Inbound::Message(Received {
        id: MessageId(id.into()),
        at: Destination {
            chat: ChatId(chat.into()),
            thread: thread.map(|root| ThreadId(root.into())),
        },
        chat_kind: ChatKind::Group,
        addressee,
        sender: UserId(sender.into()),
        sender_kind: SenderKind::Person,
        text: text.into(),
        images: Vec::new(),
        picked: None,
    })
}

impl Harness {
    async fn say_in(&self, chat: &str, id: &str, thread: Option<&str>, text: &str) {
        self.inject.send(message(chat, id, thread, text)).await.unwrap();
    }

    /// 提问者在群里 @ 机器人。
    async fn say(&self, id: &str, thread: Option<&str>, text: &str) {
        self.say_in(CHAT, id, thread, text).await;
    }

    /// `sender` 在群的线程里写给 `addressee`。
    async fn say_as(&self, sender: &str, id: &str, thread: &str, addressee: Addressee, text: &str) {
        let message = group_message(CHAT, id, Some(thread), sender, addressee, text);
        self.inject.send(message).await.unwrap();
    }

    /// 提问者在私聊里写消息。
    async fn say_directly(&self, id: &str, text: &str) {
        let message = Inbound::Message(Received {
            id: MessageId(id.into()),
            at: direct(),
            chat_kind: ChatKind::Direct,
            addressee: Addressee::Bot,
            sender: UserId(ASKER.into()),
            sender_kind: SenderKind::Person,
            text: text.into(),
            images: Vec::new(),
            picked: None,
        });
        self.inject.send(message).await.unwrap();
    }

    /// 有人点了线程 `root` 里工作 `work` 的停止按钮。
    async fn press_stop(&self, root: &str, work: &WorkId) {
        let stop = Inbound::Stop {
            at: thread(root),
            work: work.clone(),
        };
        self.inject.send(stop).await.unwrap();
    }

    /// 最近一张状态卡片所说的工作。
    fn last_work(&self) -> WorkId {
        self.last_work.lock().unwrap().clone().expect("a card was posted")
    }

    async fn click(&self, root: &str, user: &str, approval: &ApprovalId, choice: Choice) {
        let click = Inbound::Decision {
            at: thread(root),
            user: UserId(user.into()),
            approval: approval.clone(),
            choice,
        };
        self.inject.send(click).await.unwrap();
    }

    async fn next(&mut self) -> Sent {
        tokio::time::timeout(WAIT, self.sent.recv())
            .await
            .expect("the server sent nothing in time")
            .expect("the channel is alive")
    }

    /// 等到目前为止的消息都进了各自对话的收件箱：路由按收到的顺序转交，所以它拒绝了名单外的这一条时，
    /// 前面的都已转交。
    async fn routed_so_far(&mut self) {
        self.say_in("C2", "m1", None, "hello").await;
        let unauthorized = self.replies.unauthorized.clone();
        self.posted(&thread_in("C2", "m1"), unauthorized).await;
    }

    /// 期望 `text` 发到了 `to`，返回它成为的消息。
    async fn posted(&mut self, to: &Destination, text: impl Into<String>) -> MessageRef {
        let text = text.into();
        match self.next().await {
            Sent::Post {
                to: actual,
                text: sent,
                posted,
            } => {
                assert_eq!((&actual, &sent), (to, &text));
                posted
            }
            other => panic!("expected a post of {text:?}, got {other:?}"),
        }
    }

    /// 等到 `at` 中的消息 `id` 得到回执。
    async fn acknowledged(&mut self, at: &Destination, id: &str) {
        let expected = MessageRef {
            at: at.clone(),
            id: MessageId(id.into()),
        };
        let acknowledged = async { while self.acknowledged.recv().await.expect("the channel is alive") != expected {} };
        let waited = tokio::time::timeout(WAIT, acknowledged).await;
        waited.unwrap_or_else(|_| panic!("{id} is not acknowledged in time"));
    }

    /// 期望状态卡片 `posted` 换成了另一个样子，返回它。
    async fn redrawn(&mut self, posted: &MessageRef) -> WorkCard {
        match self.next().await {
            Sent::Work { posted: actual, card } => {
                assert_eq!(actual, *posted);
                card
            }
            other => panic!("expected a change of the card {posted:?}, got {other:?}"),
        }
    }

    /// 期望状态卡片 `posted` 说工作停下了，原因是 `title`。
    async fn halted(&mut self, posted: &MessageRef, title: impl Into<String>) {
        let card = self.redrawn(posted).await;
        assert_eq!((card.title, card.state), (title.into(), WorkState::Stopped));
    }

    /// 期望早先的进程留下的状态卡片 `posted` 重新说工作在进行。
    async fn revived(&mut self, posted: &MessageRef) {
        let card = self.redrawn(posted).await;
        assert_eq!(
            (card.title, card.state),
            (self.replies.working.clone(), WorkState::Running)
        );
    }

    /// 期望状态卡片 `status` 已收起：没有走过一步的删除，走过的写明怎样结束。
    async fn closed_status(&mut self, status: &MessageRef, state: WorkState) {
        match self.next().await {
            Sent::Deleted(posted) => assert_eq!(posted, *status),
            Sent::Work { posted, card } => assert_eq!((&posted, card.state), (status, state)),
            other => panic!("expected the card {status:?} to be closed, got {other:?}"),
        }
    }

    /// 期望状态为 `status` 的工作以 `text` 回答：回答另发一条，卡片随后收起。
    async fn answered_below(&mut self, status: &MessageRef, text: impl Into<String>) {
        self.posted(&status.at, text).await;
        self.closed_status(status, WorkState::Done).await;
    }

    /// 期望状态为 `status` 的工作没有给出回答就结束了，原因是 `text`。
    async fn noticed(&mut self, status: &MessageRef, text: impl Into<String>) {
        self.posted(&status.at, text).await;
        self.closed_status(status, WorkState::Stopped).await;
    }

    /// 期望状态为 `status` 的工作因 `why` 失败，并给人一个“重试”。
    async fn failed(&mut self, status: &MessageRef, why: &str) {
        let asked = Sent::Asked {
            to: status.at.clone(),
            question: format!("{}{why}", self.replies.failed),
            options: vec![self.replies.retry.clone()],
        };
        assert_eq!(self.next().await, asked);
        self.closed_status(status, WorkState::Stopped).await;
    }

    /// 期望 `text` 发到 `to`，也出现在聊天本身。
    async fn announced(&mut self, to: &Destination, text: impl Into<String>) {
        let announced = Sent::Announced {
            to: to.clone(),
            text: text.into(),
        };
        assert_eq!(self.next().await, announced);
    }

    /// 状态卡片发到 `to`，随后是 `answer`。
    async fn answered(&mut self, to: &Destination, answer: &str) {
        let status = self.posted(to, self.replies.working.clone()).await;
        self.answered_below(&status, answer).await;
    }

    /// 期望 `echo` 调用的卡片 `card` 关闭，写明结果，以及是谁决定的（有人决定时）。
    async fn closed(&mut self, card: &MessageRef, user: Option<&str>, result: ApprovalResult) {
        assert_eq!(self.next().await, closing(card, user, result));
    }

    /// 期望 `to` 中有 echo 调用 `{"text": "done"}` 的审批卡片。
    async fn card(&mut self, to: &Destination) -> (ApprovalId, MessageRef) {
        match self.next().await {
            Sent::Card {
                to: actual,
                id,
                card,
                posted,
            } => {
                assert_eq!(&actual, to);
                assert_eq!(card, echo_card());
                (id, posted)
            }
            other => panic!("expected an approval card, got {other:?}"),
        }
    }

    /// 下一次结束的运行的记录。
    async fn ran(&mut self) -> RunRecord {
        tokio::time::timeout(WAIT, self.ran.recv())
            .await
            .expect("no run ended in time")
            .expect("the sink is alive")
    }

    async fn event(&mut self) -> ServerEvent {
        tokio::time::timeout(WAIT, self.events.recv())
            .await
            .expect("the server reported nothing in time")
            .expect("the sink is alive")
    }

    fn requests(&self) -> Vec<Vec<String>> {
        self.sessions
            .provider
            .requests()
            .iter()
            .map(|request| summarize(&request.messages))
            .collect()
    }

    /// 等模型收到第 `count` 次请求。
    async fn requested(&self, count: usize) {
        let asked = async {
            while self.requests().len() < count {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(WAIT, asked)
            .await
            .expect("the model was not asked in time");
    }

    /// 进程此刻被杀掉时留下的东西，以及接手它的进程里按 `steps` 回答的模型：会话与 backlog 各抄一份，
    /// 本服务器之后再写什么都不算数。
    async fn killed(&self, steps: Vec<FauxStep>) -> Setup {
        let (store, backlog) = (MemoryStore::default(), MemoryBacklog::default());
        let written = &self.sessions.store;
        for header in written.headers(&TranscriptQuery::default()).await.unwrap() {
            store.create(&header).await.unwrap();
            let records = written.read(&header.id).await.unwrap().records;
            for (seq, record) in (1..).zip(&records) {
                store.append(&header.id, seq, record).await.unwrap();
            }
            store.close(&header.id);
        }
        for kept in self.backlog.pending().await.unwrap() {
            let (key, record) = kept.unwrap();
            backlog.keep(&key, &record).await.unwrap();
        }
        Setup {
            store: Some(Arc::new(store)),
            backlog: Arc::new(backlog),
            ..answering(steps)
        }
    }

    /// 停止服务器；返回它留下的东西，以及接手它的进程里按 `steps` 回答的模型。
    async fn stopped(self, steps: Vec<FauxStep>) -> Setup {
        let left = Setup {
            store: Some(self.sessions.store.clone()),
            backlog: self.backlog.clone(),
            ..answering(steps)
        };
        self.stop().await.unwrap();
        left
    }

    async fn stop(self) -> Result<(), ImError> {
        self.cancel.cancel();
        self.server.await.unwrap()
    }

    /// 停止服务器并等它返回；然后取出它在此期间发出与报告的内容。各对话并发停止，
    /// 所以不同线程的内容可能交错。
    async fn stop_and_take(mut self) -> (Vec<Sent>, Vec<ServerEvent>) {
        self.cancel.cancel();
        (&mut self.server).await.unwrap().unwrap();
        let sent = std::iter::from_fn(|| self.sent.try_recv().ok()).collect();
        let events = std::iter::from_fn(|| self.events.try_recv().ok()).collect();
        (sent, events)
    }
}

fn key(root: &str) -> SessionKey {
    SessionKey {
        platform: PLATFORM.into(),
        at: thread(root),
    }
}

/// 聊天 `chat` 中消息 `root` 下的线程。
fn thread_in(chat: &str, root: &str) -> Destination {
    Destination {
        chat: ChatId(chat.into()),
        thread: Some(ThreadId(root.into())),
    }
}

/// 与提问者私聊的那个对话。
fn direct_key() -> SessionKey {
    SessionKey {
        platform: PLATFORM.into(),
        at: direct(),
    }
}

/// 没做完的工作在 [`pending`] 中的写法：它的 ID 是随机的。
const WORK: &str = "work";

/// `backlog` 中待处理事件的 ID，按保存顺序；没做完的工作写作 [`WORK`]。
async fn pending(backlog: &MemoryBacklog) -> Vec<String> {
    let pending = backlog.pending().await.unwrap();
    let event = |kept: Result<(EventKey, String), String>| match kept.unwrap().0.event {
        work if work.starts_with("work:") => WORK.to_string(),
        event => event,
    };
    pending.into_iter().map(event).collect()
}

/// `echo` 调用的卡片显示的内容。
fn echo_card() -> ApprovalCard {
    ApprovalCard {
        tool: "echo".into(),
        summary: r#"{"text":"done"}"#.into(),
        reason: "echo needs approval".into(),
    }
}

/// 只有一次 `echo` 调用的一步，模型没有说它要做什么。
fn echo_step() -> WorkStep {
    let call = r#"echo {"text":"done"}"#;
    WorkStep {
        title: call.into(),
        details: call.into(),
    }
}

/// `echo` 调用的卡片 `posted` 换成了 `result`，写明由 `user` 决定（有人决定时）。
fn closing(posted: &MessageRef, user: Option<&str>, result: ApprovalResult) -> Sent {
    Sent::Closed {
        posted: posted.clone(),
        card: echo_card(),
        user: user.map(|user| UserId(user.into())),
        result,
    }
}

fn echo_call() -> FauxStep {
    FauxStep::tool_call("c1", "echo", json!({"text": "done"}))
}
