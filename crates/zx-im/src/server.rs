//! 服务端及其契约：会话键、运维人员的 [`ServerSink`]、配置，以及服务端本身。
//!
//! - `replies`：服务端在模型回答之外发出的文案
//! - `access`：谁可以使用服务端，宿主可以在运行期间替换
//! - `shared`：所有对话共用的部分：设置、agent、运行名额与出站超时
//! - `router`：接收每个平台事件，交给其对话的 worker
//! - `worker`：一个对话：它的会话、它的运行，以及等待这些运行的输入
//! - `admission`：一个对话同时可以有多少输入在等待
//! - `outlet`：对话往哪里发消息，以及它持有的会话
//! - `talk`：人与同伴说的话，按模型读到、会话记下的形式
//! - `render`：说明对话的工作如何结束的文字
//! - `progress`：运行进行中告诉其对话的内容：它的审批，以及它接着继续的回答
//! - `status`：每次运行的状态消息，保存下来以便重启后替换
//! - `received`：每条消息在处理完之前的回执，以及早先的进程留在 backlog 中未处理的内容
//! - `trigger`：服务端不经消息开始的对话，以及请求开始它们的句柄
//! - `usage`：一天的工作总共与每个聊天可以用多少，以及用了多少
//! - `peers`：可以互相 @ 的其他 agent，以及会话记录里与它们的往来
//! - `worktrees`：每个对话自己的 git worktree：建、重建与过期后的删除

mod access;
mod admission;
mod outlet;
mod peers;
mod progress;
mod received;
mod render;
mod replies;
mod router;
mod shared;
mod status;
mod talk;
mod trigger;
mod usage;
mod worker;
mod worktrees;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zx_ai::Usage;
use zx_core::events::{ApprovalResult, RunOutcome};
use zx_core::{Agent, compaction};

pub use self::access::Access;
pub use self::peers::Peer;
pub(crate) use self::peers::check as check_peers;
use self::received::{complete_handled, left_pending};
pub use self::replies::Replies;
pub(crate) use self::replies::{CONVERSATION, CONVERSATION_SECTION};
use self::router::{Channels, Router, RouterSetup};
use self::shared::Shared;
pub(crate) use self::shared::timed;
pub(crate) use self::status::StatusFiles;
pub use self::status::StatusStore;
use self::status::{left_behind, replace_left_behind};
pub use self::trigger::{Trigger, Triggers};
pub use self::usage::{ChatUsage, DailyLimit, InvalidDailyLimit, UsageStore};
pub use self::worktrees::Worktrees;
use crate::{ApprovalId, Backlog, ChatId, Destination, ImChannel, ImError, MemoryBacklog, ThreadId, UserId};

const DEFAULT_MAX_RUNNING: NonZeroUsize = NonZeroUsize::new(4).expect("4 is not zero");
const DEFAULT_MAX_CONVERSATIONS: NonZeroUsize = NonZeroUsize::new(128).expect("128 is not zero");
const DEFAULT_PENDING_MESSAGES: NonZeroUsize = NonZeroUsize::new(32).expect("32 is not zero");
const DEFAULT_PENDING_BYTES: NonZeroUsize = NonZeroUsize::new(256 * 1024).expect("256 KiB is not zero");
const DEFAULT_IDLE: Duration = Duration::from_secs(30 * 60);
/// 够一次请求加几轮修改；再多往往是在原地打转，该由人来决定。
const DEFAULT_MAX_PEER_TURNS: NonZeroUsize = NonZeroUsize::new(6).expect("6 is not zero");
/// 两条文本消息（每条 `platform::MAX_TEXT_CHARS`）：更长的回答作为文件读起来比一串消息更好。
const DEFAULT_LONG_ANSWER_CHARS: NonZeroUsize = NonZeroUsize::new(8000).expect("8000 is not zero");

/// 一个对话，有自己的会话：一个私聊，或群里的一个线程。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub platform: String,
    pub chat: ChatId,
    /// 群里的线程；私聊为 `None`，整个私聊就是一个对话。
    pub thread: Option<ThreadId>,
}

/// 对话的会话所带的标签：它的平台、它的聊天，以及它的线程（私聊为空）。
const PLATFORM_LABEL: &str = "im.platform";
const CHAT_LABEL: &str = "im.chat";
const THREAD_LABEL: &str = "im.thread";

impl SessionKey {
    /// 本对话的会话所带的标签，不管 agent 把会话存在哪种存储里：
    /// 服务端把它们交给为这个对话创建的每个会话，
    /// 并通过按标签查询来重新找到对话的会话（[`TranscriptQuery`](zx_core::transcript::TranscriptQuery)）。
    /// 私聊的线程标签为空，这样查询它的会话时永远不会找到某个线程的会话。
    pub fn labels(&self) -> BTreeMap<String, String> {
        let thread = self.thread.as_ref().map(|thread| thread.0.clone());
        BTreeMap::from([
            (PLATFORM_LABEL.to_string(), self.platform.clone()),
            (CHAT_LABEL.to_string(), self.chat.0.clone()),
            (THREAD_LABEL.to_string(), thread.unwrap_or_default()),
        ])
    }

    /// 会话带有 `labels`（形如 [`labels`](Self::labels) 给出的）的那个对话；对于其他用途的会话为
    /// `None`。
    pub(crate) fn of_labels(labels: &BTreeMap<String, String>) -> Option<Self> {
        let thread = labels.get(THREAD_LABEL)?;
        Some(Self {
            platform: labels.get(PLATFORM_LABEL)?.clone(),
            chat: ChatId(labels.get(CHAT_LABEL)?.clone()),
            thread: (!thread.is_empty()).then(|| ThreadId(thread.clone())),
        })
    }

    /// 服务端在 `platform` 上发消息到 `at` 的那个对话：私聊，或线程。
    pub(crate) fn at(platform: String, at: Destination) -> Self {
        Self {
            platform,
            chat: at.chat,
            thread: at.thread,
        }
    }

    /// 服务端为这个对话发消息的地方：私聊，或线程。
    pub(crate) fn destination(&self) -> Destination {
        Destination {
            chat: self.chat.clone(),
            thread: self.thread.clone(),
        }
    }
}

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
    /// 一条发给机器人的消息来自服务端不服务的聊天，得到了 [`Replies::unauthorized`]：它来自哪里、
    /// 谁写的，即把该聊天加进 [`ServerConfig::served_chats`] 或把这个人加进
    /// [`ServerConfig::approvers`] 所需的 ID。
    Unauthorized { key: SessionKey, user: UserId },
    /// `source` 的一个 [`Trigger`] 开启了对话 `key` 的线程，该对话正在回答它的提示词。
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
    /// 服务端在其中回答的聊天，按平台区分。来自其他聊天的消息只得到 [`Replies::unauthorized`]。
    /// [`Server::access`] 在服务端运行期间替换这个名单与 [`approvers`](Self::approvers)。
    pub served_chats: Vec<(String, ChatId)>,
    /// 在没有自己审批人的聊天里（[`chats`](Self::chats)），其点击能决定审批的用户，按平台区分。
    /// 其他人点击只得到 [`Replies::not_approver`]，不决定任何事。
    pub approvers: Vec<(String, UserId)>,
    /// [`served_chats`](Self::served_chats) 中有自己的 agent、审批人或每日上限的聊天。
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
    /// 对话多久没有输入后释放它的会话。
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
    /// 在每次运行期间保存其状态，这样崩溃或被杀掉时不会留下一直说工作还在进行的线程。
    ///
    /// 下次启动时把这些状态替换为 [`Replies::interrupted`]。默认为 `None`，什么也不保存；程序
    /// `zx-im` 把它们存在存放会话的地方：会话目录下的文件，或 Postgres。
    pub statuses: Option<Arc<dyn StatusStore>>,
    /// 从每条消息到达起保存它直到处理完，并识别出重复投递的消息（[`Backlog`]）。默认为
    /// [`MemoryBacklog`]，重启后什么也不保留；程序 `zx-im` 把 backlog 存在存放会话的地方。
    pub backlog: Arc<dyn Backlog>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            cwd: PathBuf::from("."),
            worktrees: None,
            served_chats: Vec::new(),
            approvers: Vec::new(),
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
            statuses: None,
            backlog: Arc::new(MemoryBacklog::default()),
        }
    }
}

/// 服务端所服务的某个聊天自己的设置，取代 [`ServerConfig`] 给所有聊天的设置：
/// 例如在讨论生产环境的聊天里用一个只读的 agent，审批人也更少。
pub struct ChatConfig {
    pub platform: String,
    pub chat: ChatId,
    /// 该聊天的对话所属会话的 agent，取代服务端的 agent。它把会话存在服务端 agent 的存储里，
    /// 服务端启动时就在那里查找每个对话的会话。
    pub agent: Option<Agent>,
    /// 在该聊天里（在其平台上）其点击能决定审批的用户，取代 [`ServerConfig::approvers`]。
    pub approvers: Option<Vec<UserId>>,
    /// 该聊天的工作一天可以用多少，在 [`ServerConfig::daily`] 以内。
    pub daily: DailyLimit,
}

/// 像聊天里的一个人那样回答聊天消息，每个对话一个会话。
///
/// 会话属于该 agent，在有自己 agent 的聊天里则属于那个 agent（[`ServerConfig::chats`]）：
/// 由它选择模型、工具、策略与上限，并把会话存在它的存储里，其中 [`SessionKey::labels`]
/// 标出属于某个对话的会话。
/// 这些会话的审批必须等待宿主（[`ApprovalMode::Wait`](zx_core::policy::ApprovalMode::Wait)）：
/// 服务端在对话里为每个请求发一张卡片，审批人点击时解决该请求。打不开的会话会在
/// [`Replies::cannot_open`] 之后报告给对话；下一条消息会再试。
///
/// - 一个私聊是一个对话。单独发 `/new` 立即为这个对话开始一个新会话，之前的会话保留：
///   进行中的运行先被取消，在那次运行结束前提的问题在新会话里回答。
/// - 在群里，@ 机器人的消息会在其下开一个线程，每个线程是一个对话。在别人开的线程里第一次 @
///   机器人时，会读取那里之前说过的内容（[`ImChannel::thread_history`]），除非之前先发了 `/new`。
/// - 在机器人参与的线程里，一条消息在 @ 了机器人时得到回答；或者它来自机器人刚回答过的人、没有 @
///   任何人、且中间没有别人说话（同伴不算）时也得到回答。那里的其他消息只记录下来，供下次回答使用。
///   来自群的消息带着发送人的名字交给模型。
/// - 已在运行的对话把它要回答的消息作为插话接收，并确认收到（[`ImChannel::acknowledge`]）。
/// - 同伴（[`ServerConfig::peers`]）的 @ 与人的一样得到回答，但它不插进运行，而是等运行结束后单独回答；
///   它的文字不当作命令。它提问时，回答另发一条消息 @ 它；它答复 agent 的提问时，回答是给人的，不再 @
///   它，这样往来才会结束。没有给出回答的运行（被取消、超时或失败）不 @ 任何人，由人处理。
/// - 平台上有同伴时，线程里的回答都另发一条消息，因为同伴听不到对消息的改动。
/// - 单独发 `/cancel` 取消对话的运行。
/// - 最多同时运行 [`ServerConfig::max_running`] 个对话。
/// - 审批请求变成卡片；审批人点击即做出决定，不管审批如何结束，卡片都显示结果。
/// - [`Trigger`] 不经消息开始一个对话（[`Server::triggers`]）：
///   它在服务端所服务的聊天里发的消息开出一个线程，在其中提出它的提示词。它与一次 @ 一样计入
///   [`ServerConfig::max_conversations`]，不存进 backlog：停机前没有开始的触发会丢失。
/// - 所有聊天或某个聊天当天的用量用完后（[`ServerConfig::daily`]、[`ChatConfig::daily`]），
///   那里不再开始工作：消息或 `/compact` 得到 [`Replies::daily_limit`]，触发则被报告。
///   进行中的工作会完成。
/// - 对通道除 [`ImChannel::run`] 以外的每次调用，以及对 [`ServerConfig::statuses`]、
///   [`ServerConfig::usage_store`] 和对 [`ServerConfig::backlog`] 除 [`Backlog::keep`]
///   以外的每次调用，最多可以用 30 秒；更久就算失败。内置平台的调用等待限频的时间更短，合计 20 秒，
///   这样被平台限频的调用以限频而非太慢的原因失败。
pub struct Server {
    config: ServerConfig,
    agent: Agent,
    sink: Arc<dyn ServerSink>,
    /// [`triggers`](Self::triggers) 分发其克隆的句柄，以及这些克隆发送的内容。
    triggers: Triggers,
    triggered: mpsc::Receiver<Trigger>,
    /// `config` 的名单，[`access`](Self::access) 把它分发出去供替换。
    access: Access,
}

impl Server {
    /// 按 `config` 运行的服务端，其对话是 `agent` 的会话（有自己 agent 的聊天除外），并向 `sink`
    /// 报告。
    ///
    /// [`ServerConfig::idle`] 为零，有同伴（[`ServerConfig::peers`]）的字段为空或重复，或有自己设置的聊天
    /// （[`ServerConfig::chats`]）不在 [`ServerConfig::served_chats`] 中、或给出了不止一次时，
    /// 返回配置错误。名单在这里、用它们创建服务端时检查，之后不再检查：之后（服务端运行前或运行中）被
    /// [`Access::replace`] 从名单中去掉的聊天，只是不再用到它的设置。
    pub fn new(mut config: ServerConfig, agent: Agent, sink: Arc<dyn ServerSink>) -> Result<Self, ImError> {
        if config.idle.is_zero() {
            return Err(ImError::Config("the idle time must be greater than zero".into()));
        }
        check_peers(&config.peers).map_err(ImError::Config)?;
        let (triggers, triggered) = Triggers::channel();
        let access = Access::new(
            std::mem::take(&mut config.served_chats),
            std::mem::take(&mut config.approvers),
        );
        served_once(&config.chats, &access)?;
        Ok(Self {
            config,
            agent,
            sink,
            triggers,
            triggered,
            access,
        })
    }

    /// 宿主在这里请求本服务端不经消息开始对话，例如定时或为一条告警（[`Trigger`]）。在
    /// [`run`](Self::run) 之前请求的会等它开始；服务端停止后，[`Triggers::start`] 返回 false。
    pub fn triggers(&self) -> Triggers {
        self.triggers.clone()
    }

    /// 宿主在这里替换服务端在其中回答的聊天，以及其点击能决定审批的用户（[`Access::replace`]），
    /// 服务端运行前和运行中都可以，例如配置变化时。
    pub fn access(&self) -> Access {
        self.access.clone()
    }

    /// 服务 `channels`，直到 `cancel` 被触发或某个通道失败。
    ///
    /// 停止时取消各次运行，并等每个对话都发出了结束方式（被取消的运行发 [`Replies::stopped`]）。
    /// 到那时还没处理的消息，无论在等运行名额、作为插话发进运行却没被接收，还是停机期间收到的，
    /// 都留在 [`backlog`](ServerConfig::backlog) 中待处理。随后返回通道的错误。
    /// 两个通道的平台名相同，或同伴所在平台的通道不与机器人往来，属于配置错误。
    ///
    /// 服务端启动时，先按保存的顺序处理 backlog 中待处理的内容，再处理新的。有
    /// [`ServerConfig::statuses`] 时，在接收任何内容之前读取早先的进程留下的状态，
    /// 然后在服务端运行期间替换为 [`Replies::interrupted`]：每个只试一次，然后忘掉。
    /// 停机时放弃剩下的，它们留到下次启动。
    pub async fn run(self, channels: Vec<Arc<dyn ImChannel>>, cancel: &CancellationToken) -> Result<(), ImError> {
        let channels = by_platform(channels)?;
        reach_peers(&channels, &self.config.peers)?;
        // 服务端自己的句柄在这里丢弃，这样 router 不在之后触发就会失败。
        let Server {
            config,
            agent,
            sink,
            triggers: _,
            triggered,
            access,
        } = self;
        let backlog = Arc::clone(&config.backlog);
        let shared = Arc::new(Shared::new(config, agent, access, Arc::clone(&sink)));
        shared.index_sessions().await?;
        shared.load_usage().await?;
        // 在任何运行能开始之前读取，这样其中不会有本进程的状态。
        let left = left_behind(&shared).await;
        // 在任何通道运行之前读取，这样其中不会有本进程存的内容。
        let pending = left_pending(&shared, backlog.as_ref()).await;
        let stop = cancel.child_token();
        let replacing = tokio::spawn(replace_left_behind(
            left,
            channels.clone(),
            Arc::clone(&shared),
            stop.clone(),
        ));
        let (receipts, completing) = complete_handled(Arc::clone(&backlog), Arc::clone(&sink), stop.clone());
        let sweeping = tokio::spawn(worktrees::sweep(Arc::clone(&shared)));
        let mut router = Router::new(RouterSetup {
            channels,
            shared,
            stop,
            replacing,
            receipts,
            backlog,
            triggered,
        });
        // 就像它们现在才到达，先于本进程收到的任何内容。
        for (platform, event) in pending {
            router.route(platform, event);
        }
        let result = router.run().await;
        sweeping.abort();
        // 所有回执随 router 一起消失：任务把停机前处理完的消息标为完成，然后结束。
        if let Err(error) = completing.await {
            sink.emit(&ServerEvent::Failed {
                key: None,
                error: format!("completing handled messages in the backlog failed: {error}"),
            });
        }
        result
    }
}

/// `chats` 中的某个聊天不在 `served` 中，或给出了不止一次时返回错误。
fn served_once(chats: &[ChatConfig], served: &Access) -> Result<(), ImError> {
    let mut seen = HashSet::new();
    for ChatConfig { platform, chat, .. } in chats {
        if !served.serves(platform, chat) {
            return Err(ImError::Config(format!(
                "the chat {platform}:{chat} has settings of its own but is not served"
            )));
        }
        if !seen.insert((platform, chat)) {
            return Err(ImError::Config(format!(
                "the chat {platform}:{chat} has settings of its own more than once"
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
    for Peer { platform, .. } in peers {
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
            chat: ChatId(chat.into()),
            thread: thread.map(|thread| ThreadId(thread.into())),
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
