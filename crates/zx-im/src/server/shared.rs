//! 所有对话共用的部分：设置、谁可以使用服务端、各 agent 及它们保持打开的会话、聊天自己的设置、
//! 运行名额、当天用量、用户的名字，以及出站超时及其报告。

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use zx_ai::Usage;
use zx_core::Agent;
use zx_core::transcript::TranscriptQuery;
use zx_util::sync::lock;

use super::usage::{ChatUsage, DayUsage, today};
use super::{ChatConfig, ServerConfig, ServerEvent, ServerSink, SessionKey};
use crate::platform::RATE_LIMIT_BUDGET;
use crate::{ChatId, ImChannel, ImError, On, UserId};

/// 服务端等待的每次调用的时限（[`timed`]）：足够容纳平台的限频排队，
/// 又短到停止响应的平台不会把一个对话拖住好几分钟。
const OUTBOUND_TIMEOUT: Duration = Duration::from_secs(30);

/// 送不出的内容每次失败之后隔多久再试。分不出平台是暂时不通还是不肯收，所以次数有限：
/// 先挨过网络抖动，再挨过平台十来分钟的故障。
const RETRY_AFTER: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(2 * 60),
    Duration::from_secs(10 * 60),
];

// 被平台限频的调用在服务端停止等待之前就以限频失败。
const _: () = assert!(RATE_LIMIT_BUDGET.as_secs() < OUTBOUND_TIMEOUT.as_secs());

/// 每个对话都读取的设置与资源。
pub(super) struct Shared {
    pub(super) config: ServerConfig,
    /// 为没有自己 agent 的聊天里的每个对话制作会话，并在对话持有期间保持它打开；
    /// 查找每个对话的会话，每个 agent 都把会话存在它的存储里。
    agent: Agent,
    pub(super) sink: Arc<dyn ServerSink>,
    /// 服务端停机时取消：各次运行随之取消，不再开始新的工作。
    pub(super) stop: CancellationToken,
    /// 所有对话的运行名额。Tokio 的信号量是公平的：按请求的顺序发放许可。
    pub(super) run_slots: Arc<Semaphore>,
    /// 当天的工作用了多少。
    used: Mutex<DayUsage>,
    /// 同伴的名字，以及到目前为止查到的用户名字，按平台区分；平台没给名字时用用户的 ID 代替。
    /// 数量与同伴和给机器人写消息的人数相同。
    names: Mutex<HashMap<On<UserId>, String>>,
    /// 机器人参与过的每个对话继续所在的会话：它最新的会话。启动时从存储的头部读一次，
    /// 之后随服务端创建会话更新；只有本进程为这些对话创建会话。数量与机器人参与过的对话数相同。
    sessions: Mutex<HashMap<SessionKey, LatestSession>>,
    /// 反复做的事上一次失败了、而且已经说过的对话。只在内存里：重启后最多再说一次。
    failing: Mutex<HashSet<SessionKey>>,
}

/// 对话最新的会话。
#[derive(Clone)]
pub(super) struct LatestSession {
    pub(super) id: String,
    /// 它在哪里工作：打开它之前，那里可能是要先重建的 worktree。
    pub(super) cwd: PathBuf,
}

impl Shared {
    pub(super) fn new(config: ServerConfig, agent: Agent, sink: Arc<dyn ServerSink>, stop: CancellationToken) -> Self {
        let names = config
            .peers
            .iter()
            .map(|peer| (peer.user.clone(), peer.name.clone()))
            .collect();
        Self {
            agent,
            sink,
            stop,
            run_slots: Arc::new(Semaphore::new(config.max_running.get())),
            used: Mutex::default(),
            names: Mutex::new(names),
            sessions: Mutex::default(),
            failing: Mutex::default(),
            config,
        }
    }

    /// 找出存储中每个对话的会话：带有其标签的会话中最近开始的那个。只运行一次，在路由任何消息之前。
    pub(super) async fn index_sessions(&self) -> Result<(), ImError> {
        let headers = self
            .agent
            .session_headers(&TranscriptQuery::default())
            .await
            .map_err(|error| ImError::Transport(format!("cannot read the sessions of the conversations: {error:#}")))?;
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
        let known = On::new(channel.platform(), user.clone());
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

    /// 对话 `key` 的会话所属的 agent：其聊天自己的，否则是服务端的。
    pub(super) fn agent_of(&self, key: &SessionKey) -> &Agent {
        let own = self.own(&key.chat());
        own.and_then(|own| own.agent.as_ref()).unwrap_or(&self.agent)
    }

    /// `user` 的点击能否决定对话 `key` 中的审批：用户是否在其聊天的审批人中，
    /// 或者对没有自己审批人的聊天，是否在服务端该平台的审批人中。
    pub(super) fn is_approver(&self, key: &SessionKey, user: &UserId) -> bool {
        let own = self.own(&key.chat());
        match own.and_then(|own| own.approvers.as_ref()) {
            Some(approvers) => approvers.contains(user),
            None => self.config.access.approves(&On::new(&key.platform, user.clone())),
        }
    }

    /// `platform` 上的 `user` 是不是同伴。
    pub(super) fn is_peer(&self, platform: &str, user: &str) -> bool {
        self.config
            .peers
            .iter()
            .any(|peer| peer.user.platform == platform && peer.user.id.0 == user)
    }

    /// `platform` 上有没有同伴。
    pub(super) fn has_peers(&self, platform: &str) -> bool {
        self.config.peers.iter().any(|peer| peer.user.platform == platform)
    }

    /// `platform` 上聊天 `chat` 自己的设置，如果有的话。
    fn own(&self, chat: &On<ChatId>) -> Option<&ChatConfig> {
        self.config.chats.iter().find(|own| own.chat == *chat)
    }

    /// 今天的工作是否已用完所有聊天的工作、或 `platform` 上聊天 `chat` 的工作一天可用的量：
    /// 是的话那里不再开始工作。
    pub(super) fn daily_limit_reached(&self, chat: &On<ChatId>) -> bool {
        let mut used = lock(&self.used);
        let used = used.on(today());
        let own = self.own(chat).map(|own| own.daily);
        let in_chat = used.iter().filter(|used| used.chat == *chat);
        self.config.daily.reached_by(used.iter()) || own.is_some_and(|daily| daily.reached_by(in_chat))
    }

    /// 把对话 `key` 的工作所用的 `usage` 计入当天，有用量存储时也存进去。保存失败会报告；
    /// 这里照样计入当天。
    pub(super) async fn spend(&self, key: &SessionKey, usage: &Usage) {
        let day = today();
        let used = ChatUsage::of(key.chat(), usage);
        lock(&self.used).add(day, used.clone());
        if let Some(store) = &self.config.usage_store {
            self.bounded(Some(key), "keep the day's usage", store.add(day, &used))
                .await;
        }
    }

    /// 服务端启动时，从用量存储保存的今天的用量接着计。存储给不出时返回错误。
    pub(super) async fn load_usage(&self) -> Result<(), ImError> {
        let Some(store) = &self.config.usage_store else {
            return Ok(());
        };
        let day = today();
        let chats = timed("read the day's usage", store.day(day))
            .await
            .map_err(ImError::Transport)?;
        *lock(&self.used) = DayUsage { day, chats };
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

    /// 记下对话 `key` 中反复做的事这一次是不是 `failing`；返回上一次是不是也失败了。
    pub(super) fn note_failing(&self, key: &SessionKey, failing: bool) -> bool {
        let mut all = lock(&self.failing);
        if failing {
            !all.insert(key.clone())
        } else {
            all.remove(key)
        }
    }

    /// 一件送往平台的事第 `failures` 次失败之后，等到再试的时候（[`RETRY_AFTER`]）；
    /// 不再试时为 false：次数用完了，或者正在停机。
    pub(super) async fn again_after(&self, failures: usize) -> bool {
        let Some(delay) = failures.checked_sub(1).and_then(|before| RETRY_AFTER.get(before)) else {
            return false;
        };
        tokio::select! {
            () = self.stop.cancelled() => false,
            () = tokio::time::sleep(*delay) => true,
        }
    }

    /// `records` 中读得出的，按原来的顺序；每条读不出的报告给运维人员，不影响其余的。
    pub(super) fn readable<T>(&self, records: impl IntoIterator<Item = Result<T, String>>) -> Vec<T> {
        let report = |record: Result<T, String>| record.map_err(|error| self.failed(None, error)).ok();
        records.into_iter().filter_map(report).collect()
    }
}

/// 在出站超时内执行 `operation`，每个服务端都有这个超时：用于对通道除 `run` 以外的每次调用、
/// 对用量存储，以及对 backlog 除了存入消息与触发以外的每次调用。错误说明什么没做成：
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
