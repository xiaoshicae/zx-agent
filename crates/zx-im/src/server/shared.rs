//! 所有对话共用的部分：设置、谁可以使用服务端、各 agent 及它们保持打开的会话、聊天自己的设置、
//! 运行名额、当天用量、状态、用户的名字，以及出站超时及其报告。

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Semaphore;
use zx_ai::Usage;
use zx_core::Agent;
use zx_core::transcript::TranscriptQuery;
use zx_util::sync::lock;

use super::access::Access;
use super::peers::Peer;
use super::usage::{ChatUsage, DayUsage, UsageStore, today};
use super::{
    ChatConfig, DailyLimit, Replies, ServerConfig, ServerEvent, ServerSink, SessionKey, StatusStore, Worktrees,
};
use crate::platform::RATE_LIMIT_BUDGET;
use crate::{ChatId, ImChannel, ImError, MessageRef, UserId};

/// 服务端等待的每次调用的时限（[`timed`]）：足够容纳平台的限频排队，
/// 又短到停止响应的平台不会把一个对话拖住好几分钟。
const OUTBOUND_TIMEOUT: Duration = Duration::from_secs(30);

// 被平台限频的调用在服务端停止等待之前就以限频失败。
const _: () = assert!(RATE_LIMIT_BUDGET.as_secs() < OUTBOUND_TIMEOUT.as_secs());

/// 每个对话都读取的设置与资源。
pub(super) struct Shared {
    /// 为没有自己 agent 的聊天里的每个对话制作会话，并在对话持有期间保持它打开；
    /// 查找每个对话的会话，每个 agent 都把会话存在它的存储里。
    agent: Agent,
    /// 新会话的工作目录，没有 `worktrees` 时。
    pub(super) cwd: PathBuf,
    /// 有的话，新会话在对话自己的 worktree 里工作。
    pub(super) worktrees: Option<Worktrees>,
    pub(super) sink: Arc<dyn ServerSink>,
    /// 服务的聊天，以及没有自己审批人的聊天的审批人，宿主可以在服务端运行期间替换。
    access: Access,
    /// 聊天自己的设置，按平台与聊天区分。
    chats: HashMap<String, HashMap<ChatId, OwnSettings>>,
    peers: Vec<Peer>,
    pub(super) max_peer_turns: NonZeroUsize,
    pub(super) replies: Replies,
    pub(super) max_conversations: NonZeroUsize,
    pub(super) max_pending_messages: NonZeroUsize,
    pub(super) max_pending_bytes: NonZeroUsize,
    pub(super) idle: Duration,
    pub(super) long_answer_chars: NonZeroUsize,
    /// 所有对话的运行名额。Tokio 的信号量是公平的：按请求的顺序发放许可。
    pub(super) run_slots: Arc<Semaphore>,
    /// 所有聊天的工作一天可以用多少、当天的工作用了多少，以及在进程之外保存在哪里（如果有的话）。
    daily: DailyLimit,
    used: Mutex<DayUsage>,
    usage_store: Option<Arc<dyn UsageStore>>,
    statuses: Option<Arc<dyn StatusStore>>,
    /// 同伴的名字，以及到目前为止查到的用户名字，按平台区分；平台没给名字时用用户的 ID 代替。
    /// 数量与同伴和给机器人写消息的人数相同。
    names: Mutex<HashMap<(String, UserId), String>>,
    /// 机器人参与过的每个对话继续所在的会话：它最新的会话。启动时从存储的头部读一次，
    /// 之后随服务端创建会话更新；只有本进程为这些对话创建会话。数量与机器人参与过的对话数相同。
    sessions: Mutex<HashMap<SessionKey, LatestSession>>,
}

/// 对话最新的会话。
#[derive(Clone)]
pub(super) struct LatestSession {
    pub(super) id: String,
    /// 它在哪里工作：打开它之前，那里可能是要先重建的 worktree。
    pub(super) cwd: PathBuf,
}

/// 某个聊天自己的设置（[`ChatConfig`]），供对话查找。
struct OwnSettings {
    agent: Option<Agent>,
    approvers: Option<HashSet<UserId>>,
    daily: DailyLimit,
}

impl Shared {
    /// 各对话共用的部分，取自 `config` 中除名单（由 `access` 持有）和 backlog 以外的一切。
    pub(super) fn new(config: ServerConfig, agent: Agent, access: Access, sink: Arc<dyn ServerSink>) -> Self {
        let ServerConfig {
            cwd,
            worktrees,
            // 之前已放进 `access`。
            served_chats: _,
            approvers: _,
            chats,
            peers,
            max_peer_turns,
            max_running,
            max_conversations,
            max_pending_messages,
            max_pending_bytes,
            idle,
            long_answer_chars,
            daily,
            usage_store,
            replies,
            statuses,
            // 归通道与回执使用，经由 router。
            backlog: _,
        } = config;
        let names = peers
            .iter()
            .map(|peer| ((peer.platform.clone(), peer.user.clone()), peer.name.clone()))
            .collect();
        Self {
            agent,
            cwd,
            worktrees,
            sink,
            access,
            chats: own_settings(chats),
            peers,
            max_peer_turns,
            replies,
            idle,
            long_answer_chars,
            run_slots: Arc::new(Semaphore::new(max_running.get())),
            daily,
            used: Mutex::default(),
            usage_store,
            max_conversations,
            max_pending_messages,
            max_pending_bytes,
            statuses,
            names: Mutex::new(names),
            sessions: Mutex::default(),
        }
    }

    /// 找出存储中每个对话的会话：带有其标签的会话中最近开始的那个。只运行一次，在路由任何消息之前。
    pub(super) async fn index_sessions(&self) -> Result<(), ImError> {
        let headers = self
            .agent
            .session_headers(&TranscriptQuery::default())
            .await
            .map_err(|error| ImError::Config(format!("cannot read the sessions of the conversations: {error:#}")))?;
        let mut sessions = lock(&self.sessions);
        // 最近开始的排在最前：对话的第一个就是它最新的。
        for header in headers {
            if let Some(key) = SessionKey::of_labels(&header.labels) {
                sessions.entry(key).or_insert(LatestSession {
                    id: header.id,
                    cwd: header.cwd.into(),
                });
            }
        }
        Ok(())
    }

    /// 对话 `key` 继续所在的会话，如果机器人参与过它的话。
    pub(super) fn session_of(&self, key: &SessionKey) -> Option<LatestSession> {
        lock(&self.sessions).get(key).cloned()
    }

    /// 对话 `key` 从此在会话 `id` 中继续，它在 `cwd` 里工作：这是刚为它创建的会话。
    pub(super) fn go_on_in(&self, key: &SessionKey, id: &str, cwd: &Path) {
        let latest = LatestSession {
            id: id.to_string(),
            cwd: cwd.to_path_buf(),
        };
        lock(&self.sessions).insert(key.clone(), latest);
    }

    /// 机器人参与过的对话。
    pub(super) fn conversations(&self) -> Vec<SessionKey> {
        lock(&self.sessions).keys().cloned().collect()
    }

    /// `channel` 上的 `user` 给人看的名字，只问一次，之后记住。平台不给名字时用用户的 ID；
    /// 查询失败会针对 `key` 报告一次。
    pub(super) async fn name_of(&self, channel: &dyn ImChannel, key: &SessionKey, user: &UserId) -> String {
        let known = (channel.platform().to_string(), user.clone());
        if let Some(name) = lock(&self.names).get(&known) {
            return name.clone();
        }
        let act = format!("look up the name of {user}");
        let name = self
            .bounded(Some(key), &act, channel.display_name(user))
            .await
            .flatten()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| user.0.clone());
        lock(&self.names).insert(known, name.clone());
        name
    }

    /// 把 `name` 当作 `platform` 上 `user` 的名字，此后不再查询：用于触发的来源，
    /// 它不是平台上的用户。
    pub(super) fn name_is(&self, platform: &str, user: &UserId, name: &str) {
        lock(&self.names).insert((platform.to_string(), user.clone()), name.to_string());
    }

    /// 对话 `key` 的会话所属的 agent：其聊天自己的，否则是服务端的。
    pub(super) fn agent_of(&self, key: &SessionKey) -> &Agent {
        match self.own(key).and_then(|own| own.agent.as_ref()) {
            Some(agent) => agent,
            None => &self.agent,
        }
    }

    /// `user` 的点击能否决定对话 `key` 中的审批：用户是否在其聊天的审批人中，
    /// 或者对没有自己审批人的聊天，是否在服务端该平台的审批人中。
    pub(super) fn is_approver(&self, key: &SessionKey, user: &UserId) -> bool {
        match self.own(key).and_then(|own| own.approvers.as_ref()) {
            Some(approvers) => approvers.contains(user),
            None => self.access.approves(&key.platform, user),
        }
    }

    /// 服务端是否在 `platform` 上的聊天 `chat` 里回答。
    pub(super) fn serves(&self, platform: &str, chat: &ChatId) -> bool {
        self.access.serves(platform, chat)
    }

    /// `platform` 上的 `user` 是不是同伴。
    pub(super) fn is_peer(&self, platform: &str, user: &str) -> bool {
        self.peers
            .iter()
            .any(|peer| peer.platform == platform && peer.user.0 == user)
    }

    /// `platform` 上有没有同伴。
    pub(super) fn has_peers(&self, platform: &str) -> bool {
        self.peers.iter().any(|peer| peer.platform == platform)
    }

    /// 对话 `key` 所在聊天自己的设置，如果有的话。
    fn own(&self, key: &SessionKey) -> Option<&OwnSettings> {
        self.own_chat(&key.platform, &key.chat)
    }

    /// `platform` 上聊天 `chat` 自己的设置，如果有的话。
    fn own_chat(&self, platform: &str, chat: &ChatId) -> Option<&OwnSettings> {
        self.chats.get(platform)?.get(chat)
    }

    /// 今天的工作是否已用完所有聊天的工作、或 `platform` 上聊天 `chat` 的工作一天可用的量：
    /// 是的话那里不再开始工作。
    pub(super) fn daily_limit_reached(&self, platform: &str, chat: &ChatId) -> bool {
        let (all, in_chat) = lock(&self.used).used(today(), platform, chat);
        let own = self.own_chat(platform, chat).map(|own| own.daily);
        self.daily.reached_by(all) || own.is_some_and(|daily| daily.reached_by(in_chat))
    }

    /// 把对话 `key` 的工作所用的 `usage` 计入当天，有用量存储时也存进去。保存失败会报告；
    /// 这里照样计入当天。
    pub(super) async fn spend(&self, key: &SessionKey, usage: &Usage) {
        let day = today();
        let used = ChatUsage::of(&key.platform, &key.chat, usage);
        lock(&self.used).add(day, &used);
        if let Some(store) = &self.usage_store {
            self.bounded(Some(key), "keep the day's usage", store.add(day, &used))
                .await;
        }
    }

    /// 服务端启动时，从用量存储保存的今天的用量接着计。存储给不出时返回错误。
    pub(super) async fn load_usage(&self) -> Result<(), ImError> {
        let Some(store) = &self.usage_store else {
            return Ok(());
        };
        let day = today();
        let kept = timed("read the day's usage", store.day(day))
            .await
            .map_err(ImError::Config)?;
        lock(&self.used).load(day, &kept);
        Ok(())
    }

    pub(super) fn failed(&self, key: Option<&SessionKey>, error: String) {
        self.sink.emit(&ServerEvent::Failed {
            key: key.cloned(),
            error,
        });
    }

    /// 在出站超时内执行 `operation`。失败或超时会按 [`timed`] 的措辞针对 `key` 报告给运维人员，
    /// 不留下任何结果。
    pub(super) async fn bounded<T, E: Display>(
        &self,
        key: Option<&SessionKey>,
        act: &str,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Option<T> {
        match timed(act, operation).await {
            Ok(value) => Some(value),
            Err(error) => {
                self.failed(key, error);
                None
            }
        }
    }

    pub(super) fn statuses(&self) -> Option<&dyn StatusStore> {
        self.statuses.as_deref()
    }

    /// 保存刚开始的运行的状态。失败会报告；运行继续。
    pub(super) async fn keep_status(&self, key: &SessionKey, status: &MessageRef) {
        if let Some(statuses) = self.statuses() {
            let act = format!("keep status {}", status.id);
            self.bounded(Some(key), &act, statuses.insert(key, status)).await;
        }
    }

    /// 忘掉即将被替换的状态。失败会报告。
    pub(super) async fn forget_status(&self, key: &SessionKey, status: &MessageRef) {
        if let Some(statuses) = self.statuses() {
            let act = format!("forget status {}", status.id);
            self.bounded(Some(key), &act, statuses.remove(key, status)).await;
        }
    }
}

/// 在出站超时内执行 `operation`，每个服务端都有这个超时：用于对通道除 `run` 以外的每次调用、
/// 对状态存储、对用量存储，以及对 backlog 除 `keep` 以外的每次调用。错误说明什么没做成：
/// `cannot <act>: <error>`，或 `cannot <act>: took longer than <timeout>`。
pub(crate) async fn timed<T, E: Display>(
    act: &str,
    operation: impl Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(OUTBOUND_TIMEOUT, operation).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(format!("cannot {act}: {error}")),
        Err(_) => Err(format!("cannot {act}: took longer than {OUTBOUND_TIMEOUT:?}")),
    }
}

/// `chats` 的设置，按平台与聊天区分，服务端已检查过每个只给出一次。
fn own_settings(chats: Vec<ChatConfig>) -> HashMap<String, HashMap<ChatId, OwnSettings>> {
    let mut grouped: HashMap<String, HashMap<ChatId, OwnSettings>> = HashMap::new();
    for ChatConfig {
        platform,
        chat,
        agent,
        approvers,
        daily,
    } in chats
    {
        let own = OwnSettings {
            agent,
            approvers: approvers.map(HashSet::from_iter),
            daily,
        };
        grouped.entry(platform).or_default().insert(chat, own);
    }
    grouped
}
