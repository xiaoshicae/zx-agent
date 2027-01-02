//! 服务端及其契约：会话键、运维人员的 [`ServerSink`]、配置，以及服务端本身。
//!
//! - `replies`：服务端在模型回答之外发出的文案
//! - `access`：谁可以使用服务端，宿主可以在运行期间替换
//! - `shared`：所有对话共用的部分：设置、agent、运行名额与出站超时
//! - `router`：接收每个平台事件，交给其对话的 worker
//! - `worker`：一个对话：它的会话、它的运行，以及等待这些运行的输入
//! - `admission`：一个对话同时可以有多少输入在等待
//! - `talk`：人与同伴说的话，按模型读到、会话记下的形式
//! - `ongoing`：进行中的工作在 backlog 中的记录，重启后按它接着做
//! - `received`：每条消息在处理完之前的回执，以及早先的进程留在 backlog 中未处理的内容
//! - `routines`：人在对话里设下、到点反复做的事，以及按 `timetable` 开始它们
//! - `timetable`：常驻任务到点的时刻
//! - `trigger`：服务端不经消息开始的对话，以及请求开始它们的句柄
//! - `usage`：一天的工作总共与每个聊天可以用多少，以及用了多少
//! - `peers`：可以互相 @ 的其他 agent，以及会话记录里与它们的往来
//! - `quiet`：不必再说什么的结束：向人提了问，或约了以后再看
//! - `notes`：人让 agent 记住的、对整个聊天有效的约定
//! - `chat_store`：人在聊天里设下、删除之前一直有效的东西的存取，常驻任务与笔记共用
//! - `worktrees`：每个对话自己的 git worktree：建、重建与过期后的删除

mod access;
mod admission;
mod chat_store;
mod notes;
mod ongoing;
mod peers;
mod quiet;
mod received;
mod replies;
mod router;
mod routines;
mod shared;
mod talk;
mod timetable;
mod trigger;
mod usage;
mod worker;
mod worktrees;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use zx_ai::Usage;
use zx_core::events::{ApprovalResult, RunOutcome};
use zx_core::{Agent, compaction};

pub use self::access::Access;
pub use self::notes::Notes;
pub use self::peers::Peer;
pub(crate) use self::peers::{check as check_peers, mention};
pub(crate) use self::quiet::quiet_details;
use self::received::{complete_handled, left_pending};
pub use self::replies::Replies;
use self::router::Router;
pub use self::routines::Routines;
pub(crate) use self::routines::{CheckBack, Routine, Settings, checked_in_a_row};
use self::shared::Shared;
pub(crate) use self::shared::timed;
pub(crate) use self::timetable::{Once, When};
pub(crate) use self::trigger::is_trigger;
pub use self::trigger::{Trigger, TriggerError, TriggerKind, TriggerPlace, Triggers};
pub use self::usage::{ChatUsage, DailyLimit, InvalidDailyLimit, UsageStore};
pub use self::worktrees::Worktrees;
use crate::{ApprovalId, Backlog, ChatId, Destination, ImChannel, ImError, MemoryBacklog, On, ThreadId, UserId};

const DEFAULT_MAX_RUNNING: NonZeroUsize = NonZeroUsize::new(4).expect("4 is not zero");
const DEFAULT_MAX_CONVERSATIONS: NonZeroUsize = NonZeroUsize::new(128).expect("128 is not zero");
const DEFAULT_PENDING_MESSAGES: NonZeroUsize = NonZeroUsize::new(32).expect("32 is not zero");
const DEFAULT_PENDING_BYTES: NonZeroUsize = NonZeroUsize::new(256 * 1024).expect("256 KiB is not zero");
const DEFAULT_IDLE: Duration = Duration::from_secs(30 * 60);
/// 够一次请求加几轮修改；再多往往是在原地打转，该由人来决定。
const DEFAULT_MAX_PEER_TURNS: NonZeroUsize = NonZeroUsize::new(6).expect("6 is not zero");
/// 两条文本消息（每条 `channel::MAX_TEXT_CHARS`）：更长的回答作为文件读起来比一串消息更好。
const DEFAULT_LONG_ANSWER_CHARS: NonZeroUsize = NonZeroUsize::new(8000).expect("8000 is not zero");

/// 一个对话，有自己的会话：一个私聊，或群里的一个线程。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKey {
    pub platform: String,
    /// 服务端为这个对话发消息的地方：群里的线程，或私聊本身，整个私聊就是一个对话。
    pub at: Destination,
}

/// 对话的会话所带的标签：它的平台、它的聊天，以及它的线程（私聊为空）。
const PLATFORM_LABEL: &str = "im.platform";
const CHAT_LABEL: &str = "im.chat";
const THREAD_LABEL: &str = "im.thread";

impl SessionKey {
    /// 对话所在的聊天。
    pub(crate) fn chat(&self) -> On<ChatId> {
        On::new(&self.platform, self.at.chat.clone())
    }

    /// 本对话的会话所带的标签，不管 agent 把会话存在哪种存储里：
    /// 服务端把它们交给为这个对话创建的每个会话，
    /// 并通过按标签查询来重新找到对话的会话（[`TranscriptQuery`](zx_core::transcript::TranscriptQuery)）。
    /// 私聊的线程标签为空，这样查询它的会话时永远不会找到某个线程的会话。
    pub fn labels(&self) -> BTreeMap<String, String> {
        let Destination { chat, thread } = &self.at;
        let thread = thread.as_ref().map(|thread| thread.0.clone());
        BTreeMap::from([
            (PLATFORM_LABEL.to_string(), self.platform.clone()),
            (CHAT_LABEL.to_string(), chat.0.clone()),
            (THREAD_LABEL.to_string(), thread.unwrap_or_default()),
        ])
    }

    /// 会话带有 `labels`（形如 [`labels`](Self::labels) 给出的）的那个对话；对于其他用途的会话为
    /// `None`。
    pub fn of_labels(labels: &BTreeMap<String, String>) -> Option<Self> {
        let thread = labels.get(THREAD_LABEL)?;
        Some(Self {
            platform: labels.get(PLATFORM_LABEL)?.clone(),
            at: Destination {
                chat: ChatId(labels.get(CHAT_LABEL)?.clone()),
                thread: (!thread.is_empty()).then(|| ThreadId(thread.clone())),
            },
        })
    }
}

/// 服务端的通道，按平台名。
type Channels = HashMap<String, Arc<dyn ImChannel>>;

/// 接收服务端在聊天消息之外报告的内容。在服务端的任务里调用；必须尽快返回。
pub trait ServerSink: Send + Sync {
    fn emit(&self, event: &ServerEvent);
}

/// 给运维人员的事项。
#[derive(Clone, Debug, PartialEq)]
pub enum ServerEvent {
    /// 一次审批结束了：谁做了什么决定。
    Approval(ApprovalRecord),
    /// 一个空闲的对话释放了它的会话；下一条消息会再次打开它。
    Released { key: SessionKey },
    /// 一条发给机器人的消息来自服务端不服务的聊天，得到了 [`Replies::unauthorized`]：它来自哪里、谁写的，
    /// 即把该聊天或这个人加进名单（[`ServerConfig::access`]）所需的 ID。
    Unauthorized { key: SessionKey, user: UserId },
    /// 对话 `key` 接着做早先的进程没做完的工作，这是第 `times` 次接着做它。
    Resumed { key: SessionKey, times: u32 },
    /// 对话 `key` 正在回答 `source` 的一个 [`Trigger`]，线程可能刚为它开出。
    Triggered { key: SessionKey, source: String },
    /// 聊天里没人看得到的失败，例如没能发出的回复。
    Failed { key: Option<SessionKey>, error: String },
    /// 一个对话的一次运行结束了：运维人员的指标所统计的内容。
    Ran(RunRecord),
    /// 对话 `key` 的 worktree 过期，已从 `path` 删掉（[`Worktrees`]）。
    WorktreeRemoved { key: SessionKey, path: PathBuf },
}

/// 一个对话结束的一次运行（提示词的或 `/compact` 的），连同它的用量。
#[derive(Clone, Debug, PartialEq)]
pub struct RunRecord {
    pub key: SessionKey,
    pub end: RunEnd,
    /// 发出的模型请求数，包括摘要请求与失败的尝试。
    pub model_requests: u32,
    /// 它的各次回应的用量，包括失败的尝试与摘要的回应。
    pub usage: Usage,
    /// 从拿到运行名额后开始到结束的时长，单位毫秒。
    pub duration_ms: u64,
}

/// 对话的一次运行是什么，以及如何结束。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RunEnd {
    /// 回答人们提问的一次运行，按其报告所述的结束方式。
    Prompt(RunOutcome),
    /// `/compact` 请求的摘要。
    Compaction(compaction::Outcome),
}

/// 一次已结束的审批。
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalRecord {
    pub key: SessionKey,
    pub tool_call_id: String,
    pub tool: String,
    /// 卡片；没有发出卡片时为 `None`，例如发送失败。
    pub approval_id: Option<ApprovalId>,
    /// 谁点击的；没有人做决定时为 `None`：超时、取消或失败。
    pub user: Option<UserId>,
    pub result: ApprovalResult,
    /// 结束的时刻，自 Unix 纪元以来的毫秒数。
    pub ended_ms: u64,
}

/// 谁可以使用服务端、它的会话在哪里工作，以及它同时运行多少。[`Default`] 设置的是程序 `zx-im` 在
/// im.toml 没有设置时所用的上限（docs/CONFIGURATION.md）。
pub struct ServerConfig {
    /// 新对话的会话在哪里工作，再次打开时也继续在那里工作；默认为当前目录。
    pub cwd: PathBuf,
    /// 有它时，新会话不都在 [`cwd`](Self::cwd) 里工作，而是每个对话在自己的 git worktree 里；之前在
    /// `cwd` 里开始的会话仍在那里继续。默认为 `None`。
    pub worktrees: Option<Worktrees>,
    /// 服务端在其中回答的聊天，以及其点击能决定审批的用户；宿主留一份克隆，在服务端运行期间替换它们。
    pub access: Access,
    /// [`access`](Self::access) 的聊天中有自己的 agent、审批人或每日上限的。
    /// [`Server::new`] 拒绝不在其中的聊天，以及给出两次的聊天。
    /// 之后从名单中去掉的聊天（[`Access::replace`]），其设置不再用到。
    pub chats: Vec<ChatConfig>,
    /// 可以与本服务端的 agent 互相 @ 的其他 agent；其他机器人的消息从不回答。agent 要主动 @
    /// 它们，还需要一个工具，它把 [`Peer::mention_details`] 放进自己的结果，例如程序 `zx-im` 的
    /// `mention_agent`。[`Server::new`] 拒绝字段为空或重复的同伴，[`Server::run`]
    /// 拒绝所在平台的通道不与机器人往来的（[`ImChannel::talks_to_bots`]）。
    pub peers: Vec<Peer>,
    /// 一个线程里没有人说话时，连续接下多少条同伴的消息。再来的只记录下来，对话得到
    /// [`Replies::peer_limit`]，直到有人说话。
    pub max_peer_turns: NonZeroUsize,
    /// 可以同时运行的对话数；其余的按到达顺序等待。
    pub max_running: NonZeroUsize,
    /// 同时服务的对话数：正在运行、在等运行名额，或空闲直到会话被释放。
    /// 会再开一个对话的消息不被接受（[`Replies::overloaded`]）。
    pub max_conversations: NonZeroUsize,
    /// 一个对话同时可以有多少条待处理的消息（命令除外）：从到达起，直到会话把它们记录下来或丢弃。
    /// 再多一条就不被接受。
    pub max_pending_messages: NonZeroUsize,
    /// 一个对话的待处理消息合计可以有多少 UTF-8 文本字节，因而也是单条消息的上限。
    pub max_pending_bytes: NonZeroUsize,
    /// 对话空闲多久后释放它的会话：从最后一次运行或命令结束算起，期间听到而不回答的话不重新计时。
    pub idle: Duration,
    /// 超过这个字符数的回答以 Markdown 文件 `answer.md` 发出，原文的位置换成
    /// [`Replies::answer_attached`]；文件发不出时以文本发出（[`ImChannel::send_file`]）。
    pub long_answer_chars: NonZeroUsize,
    /// 所有聊天的工作一天可以用多少。用完后，会开始工作的消息或 `/compact` 得到
    /// [`Replies::daily_limit`]，触发则只报告、不开线程。当天的用量在内存中统计，有
    /// [`usage_store`](Self::usage_store) 时也存进去。
    pub daily: DailyLimit,
    /// 保存每天的工作用量，让重启后、以及接手的副本接着统计当天（[`UsageStore`]）；
    /// 服务端启动时读取。默认为 `None`，只在内存中统计：重启后当天从头算起。
    pub usage_store: Option<Arc<dyn UsageStore>>,
    pub replies: Replies,
    /// 从每个事件（消息与触发）到来起保存它直到处理完，并识别出重复给出的；进行中的工作也保存到送出结果，
    /// 重启后接着做（[`Backlog`]）。默认为 [`MemoryBacklog`]，重启后什么也不保留；程序 `zx-im`
    /// 把 backlog 存在存放会话的地方。
    pub backlog: Arc<dyn Backlog>,
    /// 人在对话里设下的常驻任务，用同一个 [`backlog`](Self::backlog) 构造。默认为 `None`：不做常驻任务，
    /// backlog 里有早先设下的时报告出来，原样留着。
    pub routines: Option<Arc<Routines>>,
    /// 人让 agent 记住的、对整个聊天有效的约定，用同一个 [`backlog`](Self::backlog) 构造。默认为 `None`：没有笔记，
    /// backlog 里有早先记下的时报告出来，原样留着。
    pub notes: Option<Arc<Notes>>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            cwd: PathBuf::from("."),
            worktrees: None,
            access: Access::default(),
            chats: Vec::new(),
            peers: Vec::new(),
            max_peer_turns: DEFAULT_MAX_PEER_TURNS,
            max_running: DEFAULT_MAX_RUNNING,
            max_conversations: DEFAULT_MAX_CONVERSATIONS,
            max_pending_messages: DEFAULT_PENDING_MESSAGES,
            max_pending_bytes: DEFAULT_PENDING_BYTES,
            idle: DEFAULT_IDLE,
            long_answer_chars: DEFAULT_LONG_ANSWER_CHARS,
            daily: DailyLimit::default(),
            usage_store: None,
            replies: Replies::default(),
            backlog: Arc::new(MemoryBacklog::default()),
            routines: None,
            notes: None,
        }
    }
}

/// 服务端所服务的某个聊天自己的设置，取代 [`ServerConfig`] 给所有聊天的设置：
/// 例如在讨论生产环境的聊天里用一个只读的 agent，审批人也更少。
pub struct ChatConfig {
    pub chat: On<ChatId>,
    /// 该聊天的对话所属会话的 agent，取代服务端的 agent。它把会话存在服务端 agent 的存储里，
    /// 服务端启动时就在那里查找每个对话的会话。
    pub agent: Option<Agent>,
    /// 在该聊天里（在其平台上）其点击能决定审批的用户，取代 [`ServerConfig::access`] 的。
    pub approvers: Option<Vec<UserId>>,
    /// 该聊天的工作一天可以用多少，在 [`ServerConfig::daily`] 以内。
    pub daily: DailyLimit,
}

/// 像聊天里的一个人那样回答聊天消息，每个对话一个会话。
///
/// 会话属于该 agent，在有自己 agent 的聊天里则属于那个 agent（[`ServerConfig::chats`]）：
/// 由它选择模型、工具、策略与上限，并把会话存在它的存储里，其中 [`SessionKey::labels`]
/// 标出属于某个对话的会话。这些会话的审批必须等待宿主
/// （[`ApprovalMode::Wait`](zx_core::policy::ApprovalMode::Wait)）：
/// 服务端在对话里为每个请求发一张卡片，审批人点击时解决该请求。打不开的会话会在
/// [`Replies::cannot_open`] 之后报告给对话；下一条消息会再试。
///
/// - 一个私聊是一个对话。单独发 `/new` 立即为这个对话开始一个新会话，之前的会话保留：
///   进行中的运行先被取消，在那次运行结束前提的问题在新会话里回答。
/// - 在群里，@ 机器人的消息会在其下开一个线程，每个线程是一个对话。在别人开的线程里第一次 @
///   机器人时，会读取那里之前说过的内容（[`ImChannel::history`]），除非之前先发了 `/new`。
/// - 在机器人参与的线程里，人没有 @ 任何人的话也交给模型，由它决定回不回；它动手之前不显示任何东西，不必回的
///   没有任何动静。@ 了别人的与其他机器人的只记录下来，供下次回答使用。来自群的消息带着发送人的名字交给模型。
/// - @ 机器人的消息一收到就确认（[`ImChannel::acknowledge`]）；已在运行的对话把它作为插话接收。
/// - 同伴（[`ServerConfig::peers`]）的 @ 与人的一样得到回答，但它不插进运行，而是等运行结束后单独回答；
///   它的文字不当作命令。它提问时，回答 @ 它；它答复 agent 的提问时，回答是给人的，不再 @
///   它，这样往来才会结束。没有给出回答的运行（被取消、超时或失败）不 @ 任何人，由人处理。
/// - 回答总是另发一条消息：改动一条消息不提醒人，同伴也听不到。
/// - 单独发 `/cancel` 取消对话的运行。
/// - 最多同时运行 [`ServerConfig::max_running`] 个对话。
/// - 审批请求变成卡片；审批人点击即做出决定，不管审批如何结束，卡片都显示结果。触发开始的运行没有人在场，
///   它的请求不发卡片，立即拒绝，直到有人的消息插进这次运行。
/// - [`Trigger`] 不经消息开始一个对话（[`Server::triggers`]）：
///   它在服务端所服务的聊天里发的消息开出一个线程，在其中提出它的提示词。它与一次 @ 一样计入
///   [`ServerConfig::max_conversations`]，也一样先存进 backlog：停机或崩溃前没有开始的，下次启动时开始。
/// - 所有聊天或某个聊天当天的用量用完后（[`ServerConfig::daily`]、[`ChatConfig::daily`]），
///   那里不再开始工作：消息或 `/compact` 得到 [`Replies::daily_limit`]，触发则被报告。
///   进行中的工作会完成。
/// - 进行中的工作（运行或 `/compact`）也存在 backlog 里，直到结果送出：进程在此期间停止或崩溃时，
///   下次启动在原来的会话里接着做，已经开始的工具调用不再执行，只告诉模型结果未知。
///   接着做了 5 次仍没有做完的就此放弃，对话得到 [`Replies::interrupted`]。
/// - 工作的内容与触发的标题发不出时，在十几分钟里再试 4 次，仍不行就报告并放弃；停机时还没送出的由下次启动接着送。
/// - 对通道除 [`ImChannel::run`] 以外的每次调用，以及对 [`ServerConfig::usage_store`] 和对
///   [`ServerConfig::backlog`] 除了存入消息与触发以外的每次调用，最多可以用 30 秒；更久就算失败。
///   内置平台的调用等待限频的时间更短，合计 20 秒，这样被平台限频的调用以限频而非太慢的原因失败。
pub struct Server {
    config: ServerConfig,
    agent: Agent,
    sink: Arc<dyn ServerSink>,
    /// [`triggers`](Self::triggers) 分发其克隆的句柄，以及这些克隆发送的内容。
    triggers: Triggers,
    triggered: mpsc::Receiver<Trigger>,
}

impl Server {
    /// 按 `config` 运行的服务端，其对话是 `agent` 的会话（有自己 agent 的聊天除外），并向 `sink`
    /// 报告。
    ///
    /// [`ServerConfig::idle`] 为零，某个上限大到无法计数，有同伴（[`ServerConfig::peers`]）
    /// 的字段为空或重复，或有自己设置的聊天（[`ServerConfig::chats`]）不在 [`ServerConfig::access`]
    /// 中、或给出了不止一次时，返回配置错误。名单只在这里检查：之后（服务端运行前或运行中）被
    /// [`Access::replace`] 从名单中去掉的聊天，只是不再用到它的设置。
    pub fn new(config: ServerConfig, agent: Agent, sink: Arc<dyn ServerSink>) -> Result<Self, ImError> {
        if config.idle.is_zero() {
            return Err(ImError::Config("the idle time must be greater than zero".into()));
        }
        // 这三个上限各由一个信号量计数。
        let counted = [
            config.max_running,
            config.max_pending_messages,
            config.max_pending_bytes,
        ];
        if counted.iter().any(|limit| limit.get() > Semaphore::MAX_PERMITS) {
            return Err(ImError::Config(format!(
                "max_running, max_pending_messages and max_pending_bytes must each be at most {}",
                Semaphore::MAX_PERMITS
            )));
        }
        check_peers(&config.peers).map_err(ImError::Config)?;
        let (triggers, triggered) = Triggers::channel(Arc::clone(&config.backlog));
        served_once(&config)?;
        Ok(Self {
            config,
            agent,
            sink,
            triggers,
            triggered,
        })
    }

    /// 宿主在这里请求本服务端不经消息开始对话，例如定时或为一条告警（[`Trigger`]）。在
    /// [`run`](Self::run) 之前请求的会等它开始；服务端停止后，[`Triggers::start`] 报错。
    pub fn triggers(&self) -> Triggers {
        self.triggers.clone()
    }

    /// 服务 `channels`，直到 `cancel` 被触发或某个通道失败。
    ///
    /// 停止时取消各次运行，并等每个对话都说明了这一点（[`Replies::stopped`]）：它们留在 backlog 里，
    /// 下次启动接着做。
    /// 到那时还没处理的消息，无论在等运行名额、作为插话发进运行却没被接收，还是停机期间收到的，
    /// 都留在 [`backlog`](ServerConfig::backlog) 中待处理。随后返回通道的错误。
    /// 两个通道的平台名相同，或同伴所在平台的通道不与机器人往来，属于配置错误。
    ///
    /// 服务端启动时，先接着做早先的进程没做完的工作，再按保存的顺序处理 backlog 中待处理的事件，
    /// 然后才处理新的。
    pub async fn run(self, channels: Vec<Arc<dyn ImChannel>>, cancel: &CancellationToken) -> Result<(), ImError> {
        let channels = by_platform(channels)?;
        reach_peers(&channels, &self.config.peers)?;
        let shared = Arc::new(Shared::new(self.config, self.agent, self.sink, cancel.child_token()));
        shared.index_sessions().await?;
        shared.load_usage().await?;
        // 在任何通道运行之前读取，这样其中不会有本进程存的内容。
        let left = left_pending(&shared).await;
        self.triggers.open();
        let routines = shared.config.routines.clone().map(|routines| {
            let (triggers, shared) = (self.triggers.clone(), Arc::clone(&shared));
            tokio::spawn(async move { routines.run(triggers, shared).await })
        });
        let (receipts, completing) = complete_handled(Arc::clone(&shared));
        let sweeping = tokio::spawn(worktrees::sweep(Arc::clone(&shared)));
        let mut router = Router::new(channels, Arc::clone(&shared), receipts, self.triggered);
        // 先于本进程收到的任何内容。
        router.resume(left);
        let result = router.run().await;
        sweeping.abort();
        if let Some(Err(error)) = futures::future::OptionFuture::from(routines).await {
            shared.failed(None, format!("the routines stopped: {error}"));
        }
        // 所有回执随 router 一起消失，它标记完停机前处理完的消息后结束。
        if let Err(error) = completing.await {
            shared.failed(
                None,
                format!("completing handled messages in the backlog failed: {error}"),
            );
        }
        result
    }
}

/// 有自己设置的聊天中，某个不被服务，或给出了不止一次时返回错误。
fn served_once(config: &ServerConfig) -> Result<(), ImError> {
    let mut seen = HashSet::new();
    for ChatConfig { chat, .. } in &config.chats {
        if !config.access.serves(chat) {
            return Err(ImError::Config(format!(
                "the chat {chat} has settings of its own but is not served"
            )));
        }
        if !seen.insert(chat) {
            return Err(ImError::Config(format!(
                "the chat {chat} has settings of its own more than once"
            )));
        }
    }
    Ok(())
}

/// `channels` 按平台名；有两个相同时返回错误。
fn by_platform(channels: Vec<Arc<dyn ImChannel>>) -> Result<Channels, ImError> {
    let mut platforms = HashMap::new();
    for channel in channels {
        if let Some(taken) = platforms.insert(channel.platform().to_string(), channel) {
            return Err(ImError::Config(format!(
                "more than one channel is named {:?}",
                taken.platform()
            )));
        }
    }
    Ok(platforms)
}

/// `peers` 中某个同伴所在平台的通道不与机器人往来时返回错误。
fn reach_peers(channels: &Channels, peers: &[Peer]) -> Result<(), ImError> {
    for Peer { user, .. } in peers {
        let platform = &user.platform;
        if channels.get(platform).is_some_and(|channel| !channel.talks_to_bots()) {
            return Err(ImError::Config(format!(
                "peers are listed on {platform}, whose channel does not talk to other bots"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(platform: &str, chat: &str, thread: Option<&str>) -> SessionKey {
        SessionKey {
            platform: platform.into(),
            at: Destination {
                chat: ChatId(chat.into()),
                thread: thread.map(|thread| ThreadId(thread.into())),
            },
        }
    }

    #[test]
    fn a_thread_s_labels_are_not_its_chat_s() {
        let labels = |key: SessionKey| -> Vec<(String, String)> { key.labels().into_iter().collect() };
        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());

        assert_eq!(
            labels(key("slack", "C1", Some("t1"))),
            [
                pair("im.chat", "C1"),
                pair("im.platform", "slack"),
                pair("im.thread", "t1")
            ]
        );
        assert_eq!(
            labels(key("slack", "D1", None)),
            [
                pair("im.chat", "D1"),
                pair("im.platform", "slack"),
                pair("im.thread", "")
            ]
        );
    }
}
