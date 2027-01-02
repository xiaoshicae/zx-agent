//! 进行中的工作在 backlog 中的记录（[`Ongoing`]）：从开始保存到送出结果。进程在此期间结束时，
//! 下次启动按它在原来的会话里接着做。

use serde::{Deserialize, Serialize};
use zx_core::Session;
use zx_util::random::random_u64;

use super::peers::mentioned_since;
use super::quiet::last_call_ends_quietly;
use super::talk::Asker;
use super::{SessionKey, Shared};
use crate::{EventKey, MessageRef, WorkId};

/// 一项工作最多接着做几次：让进程结束的可能正是它自己，例如用光了内存，或重启了本服务。正常停机也算，
/// 因为分不出是谁停的。
pub(super) const MAX_RESUMES: u32 = 5;

/// 对话的一项进行中的工作。一个对话同时只有一项。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Ongoing {
    /// 随机，在 backlog 与状态卡片中区分各项工作。
    pub(super) id: WorkId,
    pub(super) conversation: SessionKey,
    pub(super) kind: Kind,
    /// 说明它进行到哪里的状态卡片；没能发出，或者没有人在等时没有。
    pub(super) status: Option<MessageRef>,
    /// 它所在的会话，以及它开始之前那里已有的条目数。
    session: String,
    since: usize,
    pub(super) asker: Asker,
    /// 接着做过几次。
    pub(super) resumed: u32,
    /// 要在对话里说、还没送出的内容，按顺序：先存进这里再发。运行没结束时也可能有，即它中途的回答。
    pub(super) unsent: Vec<Ending>,
    /// 它已经结束，只差送出 `unsent`。
    pub(super) ended: bool,
}

/// 一项工作在对话里给出的内容，多数在它结束时。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Ending {
    /// 模型的回答，运行没能把它完成时附上说明。
    Answer(String),
    /// 工作没有给出回答时的结束方式：没有文本，或摘要的结果。
    Notice(String),
    /// 工作失败或超时，这是原因；人可以让它再试一次。
    Failed(String),
    /// 不必再说什么：以一个提问结束，人已经看到它；或者回看时还没有结果，约了以后再看。
    Quiet,
    /// 被人取消：状态卡片说明这一点，不另发消息，因为取消它的人正看着。
    Cancelled,
}

/// 一项工作是什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Kind {
    /// 回答提问的运行。
    Run,
    /// `/compact` 的摘要。
    Compaction,
}

impl Ongoing {
    /// 对话 `conversation` 即将在 `session` 中为 `asker` 开始的工作。
    pub(super) fn new(conversation: SessionKey, session: &Session, kind: Kind, asker: Asker) -> Self {
        Self {
            id: WorkId(format!("{:016x}", random_u64())),
            conversation,
            kind,
            status: None,
            session: session.id().to_string(),
            since: entries(session),
            asker,
            resumed: 0,
            unsent: Vec::new(),
            ended: false,
        }
    }

    /// 有没有人看得到它在做：看着它，或看得到它的状态卡片。
    pub(super) fn is_seen(&self) -> bool {
        self.asker.is_watching() || self.status.is_some()
    }

    /// 它是不是在 `session` 里做的：存储里已经没有原来的会话时，对话换了新的。
    pub(super) fn is_in(&self, session: &Session) -> bool {
        self.session == session.id()
    }

    /// 会话是否已经有它的内容，即运行的提示词写了进去。摘要没有提示词，从会话现在的样子重新做。
    pub(super) fn has_begun(&self, session: &Session) -> bool {
        self.kind == Kind::Compaction || entries(session) > self.since
    }

    /// 它在 `session` 中的运行是不是以一个不必再说什么的调用结束。摘要排在那之后，不算。
    pub(super) fn ends_quietly(&self, session: &Session) -> bool {
        self.kind == Kind::Run && last_call_ends_quietly(session)
    }

    /// agent 在 `session` 中做这项工作时已经用工具 @ 过提问的同伴：那就是给它的回答，最后的回答是给人的。
    pub(super) fn settle_peer(&mut self, session: &Session) {
        if let Asker::Peer(peer) = &self.asker
            && mentioned_since(session, self.since, peer)
        {
            self.asker = Asker::Person;
        }
    }

    fn key(&self) -> EventKey {
        EventKey {
            platform: self.conversation.platform.clone(),
            chat: self.conversation.at.chat.clone(),
            event: format!("work:{}", self.id),
        }
    }

    fn record(&self) -> String {
        serde_json::to_string(self).expect("strings and numbers always encode as JSON")
    }

    /// 在它开始之前存下来。失败会报告；工作照常开始，只是进程结束后没有人接着做。
    pub(super) async fn keep(&self, shared: &Shared) {
        let (key, record) = (self.key(), self.record());
        let keep = shared.config.backlog.keep(&key, &record);
        shared
            .bounded(Some(&self.conversation), "keep the work in the backlog", keep)
            .await;
    }

    /// 存下它现在的样子。失败会报告。
    pub(super) async fn amend(&self, shared: &Shared) {
        let (key, record) = (self.key(), self.record());
        let amend = shared.config.backlog.amend(&key, &record);
        shared
            .bounded(Some(&self.conversation), "amend the work in the backlog", amend)
            .await;
    }

    /// 它的结果已经送出。失败会报告，下次启动可能再送一次。
    pub(super) async fn complete(self, shared: &Shared) {
        let key = self.key();
        let complete = shared.config.backlog.complete(&key);
        shared
            .bounded(Some(&self.conversation), "complete the work in the backlog", complete)
            .await;
    }
}

/// `session` 已有的条目数。读不到记录的会话已经关闭：接下来的运行会失败，并说明原因。
fn entries(session: &Session) -> usize {
    session
        .with_transcript(|transcript| transcript.entries().len())
        .unwrap_or_default()
}
