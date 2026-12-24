//! 对话往哪里发消息和报告（[`Outlet`]），以及说明它的工作还在进行的状态消息（[`Status`]）。

use std::sync::Arc;

use zx_ai::Usage;

use super::render::Ending;
use crate::server::{Replies, SessionKey, Shared, timed};
use crate::{Attachment, ImChannel, MessageRef, Post, Replacement, UserId};

/// 太长、不适合以消息阅读的回答所发出的文件名。
const ANSWER_FILE: &str = "answer.md";

/// 说明对话的工作还在进行的消息（[`Replies::working`]），工作结束时的内容会取代它。
pub(super) enum Status {
    /// 发送它失败了：工作结束时的内容单独发出。
    Missing,
    /// 它之后没有发过别的：工作结束时的内容替换它。
    Latest(MessageRef),
    /// 它之后发了一张审批卡片：回答发在卡片下面，这样最后读到，
    /// 状态说明这一点（[`Replies::answer_below`]）；通知则替换它。
    Covered(MessageRef),
}

impl Status {
    /// 状态之后发了一张审批卡片。
    pub(super) fn cover(&mut self) {
        *self = match std::mem::replace(self, Self::Missing) {
            Self::Latest(posted) | Self::Covered(posted) => Self::Covered(posted),
            Self::Missing => Self::Missing,
        };
    }
}

/// 对话往哪里发消息和报告。与 worker 分开，这样发送只借用这些字段，worker 自己的状态仍归 worker。它的会话
/// （`session`）与从平台读取的内容（`reading`）也由此得到。
pub(in crate::server) struct Outlet {
    pub(super) key: SessionKey,
    pub(super) channel: Arc<dyn ImChannel>,
    pub(super) shared: Arc<Shared>,
}

impl Outlet {
    pub(in crate::server) fn new(key: SessionKey, channel: Arc<dyn ImChannel>, shared: Arc<Shared>) -> Self {
        Self { key, channel, shared }
    }

    /// 在对话中发文本。失败会报告给运维人员，并返回 `None`。
    pub(super) async fn post(&self, text: String) -> Option<MessageRef> {
        self.send(&Post::Text(text)).await
    }

    /// 在对话中发 `message`。失败会报告给运维人员，并返回 `None`。
    async fn send(&self, message: &Post) -> Option<MessageRef> {
        self.shared
            .bounded(Some(&self.key), "post", self.channel.send(&self.key.at, message))
            .await
    }

    /// 当天的用量（所有聊天的或本对话所在聊天的）是否已没有余量在这里开始新工作；
    /// 是的话告诉对话（[`Replies::daily_limit`]）。
    pub(super) async fn daily_limit_refuses(&self) -> bool {
        let reached = self.shared.daily_limit_reached(&self.key.platform, &self.key.at.chat);
        if reached {
            self.post(self.replies().daily_limit.clone()).await;
        }
        reached
    }

    /// 把本对话的工作所用的 `usage` 计入当天。
    pub(super) async fn spend(&self, usage: &Usage) {
        self.shared.spend(&self.key, usage).await;
    }

    /// 发出工作还在进行的消息（[`Replies::working`]），并在工作继续之前保存下来：此后进程若结束，
    /// 下次启动会替换它。
    pub(super) async fn post_status(&self) -> Status {
        match self.post(self.replies().working.clone()).await {
            Some(status) => {
                self.shared.keep_status(&self.key, &status).await;
                Status::Latest(status)
            }
            None => Status::Missing,
        }
    }

    /// 替换一条已发的消息；没有替换时为 false。失败会报告给运维人员。
    pub(super) async fn replace(&self, posted: &MessageRef, replacement: &Replacement) -> bool {
        let act = format!("update message {}", posted.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.update(posted, replacement))
            .await
            .is_some()
    }

    /// 回答 `/cancel`，它丢弃了 `dropped` 条已提出的输入：
    /// 说明已取消它们（[`Replies::cancelled`]），
    /// 一条也没丢弃时说明没有可取消的（[`Replies::nothing_to_cancel`]）。
    pub(super) async fn answer_cancel(&self, dropped: usize) {
        let replies = self.replies();
        let text = if dropped == 0 {
            replies.nothing_to_cancel.clone()
        } else {
            replies.cancelled.clone()
        };
        self.post(text).await;
    }

    /// 告诉对话和运维人员，它的会话打不开。
    pub(super) async fn cannot_open(&self, error: &str) {
        self.post(format!("{}{error}", self.replies().cannot_open)).await;
        self.failed(format!("cannot open the session: {error}"));
    }

    /// 发出审批请求的卡片。错误说明为什么没人能做决定。
    pub(super) async fn post_card(&self, card: &Post) -> Result<MessageRef, String> {
        let post = self.channel.send(&self.key.at, card);
        timed("post the approval request", post).await
    }

    /// 把 `ending` 放到状态所在的位置；若是回答，且状态已被卡片盖住，或对话里可能有同伴，
    /// 则另发在下面：同伴听不到对消息的改动。没有发过状态时单独发出。
    ///
    /// 回答同伴 `asker` 的提问时 @ 它，不管多长都以文本发出，因为它打不开附件。
    pub(super) async fn end(&self, ending: Ending, status: Status, asker: Option<&UserId>) {
        let long = |answer: &str| answer.chars().count() > self.shared.config.long_answer_chars.get();
        let ending = match ending {
            Ending::Answer(answer) if asker.is_none() && long(&answer) => self.attach(answer).await,
            ending => ending,
        };
        let below = asker.is_some() || self.among_peers() || matches!(status, Status::Covered(_));
        match (ending, status) {
            (Ending::Answer(answer), Status::Latest(posted) | Status::Covered(posted)) if below => {
                self.answer_below(answer, posted, asker).await;
            }
            (Ending::Answer(text) | Ending::Notice(text), Status::Latest(posted) | Status::Covered(posted)) => {
                self.replace_status(text, posted).await;
            }
            (Ending::Answer(answer), Status::Missing) => {
                self.post_answer(&answer, asker).await;
            }
            (Ending::Notice(text), Status::Missing) => {
                self.post(text).await;
            }
        }
    }

    /// 对话里可能有同伴：它是一个线程，所在的平台上有同伴。
    fn among_peers(&self) -> bool {
        self.key.at.thread.is_some() && self.shared.has_peers(&self.key.platform)
    }

    /// `user` 是不是本对话所在平台上的同伴。
    pub(super) fn is_peer(&self, user: &str) -> bool {
        self.shared.is_peer(&self.key.platform, user)
    }

    /// 把太长、不适合以消息阅读的 `answer` 以 Markdown 文件发出：
    /// 工作结束时的内容就是一条说明此事的提示；文件发不出时则是回答本身，并报告给运维人员。
    async fn attach(&self, answer: String) -> Ending {
        let file = Attachment {
            name: ANSWER_FILE.into(),
            bytes: answer.into_bytes(),
        };
        let act = format!("post the answer as {ANSWER_FILE}");
        let sent = self.channel.send_file(&self.key.at, &file);
        match self.shared.bounded(Some(&self.key), &act, sent).await {
            Some(()) => Ending::Notice(self.replies().answer_attached.clone()),
            None => Ending::Answer(String::from_utf8(file.bytes).expect("the bytes of a String are UTF-8")),
        }
    }

    /// 用 `text` 替换状态 `posted`，状态无法替换时发出 `text`。
    async fn replace_status(&self, text: String, posted: MessageRef) {
        // 先忘掉：进程若在两步之间结束，状态仍说工作还在进行，就像保存状态之前那样；
        // 反过来的顺序可能让下次启动替换掉这段文字。
        self.shared.forget_status(&self.key, &posted).await;
        let replacement = Replacement::Text(text);
        // 状态已经忘掉，不另发的话它会一直说工作还在进行。
        // 平台已经收下却仍算失败的更新（超时的更新可能如此）会让文字出现两次：总比从不出现好。
        if !self.replace(&posted, &replacement).await
            && let Replacement::Text(text) = replacement
        {
            self.post(text).await;
        }
    }

    /// 把 `answer` 另发在状态 `posted` 与其后的内容下面，并让状态说明这一点。回答发不出时改为替换状态。
    async fn answer_below(&self, answer: String, posted: MessageRef, asker: Option<&UserId>) {
        // 先忘掉，同 `replace_status`。
        self.shared.forget_status(&self.key, &posted).await;
        let text = if self.post_answer(&answer, asker).await {
            self.replies().answer_below.clone()
        } else {
            // 没发出：回答占据状态的位置，在卡片上面，总比哪里都没有好。
            answer
        };
        self.replace(&posted, &Replacement::Text(text)).await;
    }

    /// 单独发出 `answer`，回答同伴 `asker` 的提问时 @ 它；没有发出时为 false。失败会报告给运维人员。
    async fn post_answer(&self, answer: &str, asker: Option<&UserId>) -> bool {
        let Some(asker) = asker else {
            return self.post(answer.to_string()).await.is_some();
        };
        let act = format!("mention {asker}");
        let mention = self.channel.mention(&self.key.at, asker, answer);
        self.shared.bounded(Some(&self.key), &act, mention).await.is_some()
    }

    pub(super) fn failed(&self, error: String) {
        self.shared.failed(Some(&self.key), error);
    }

    /// 向发送人表示消息已送到正在回答的运行。失败会报告给运维人员。
    pub(super) async fn acknowledge(&self, message: &MessageRef) {
        let act = format!("acknowledge message {}", message.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.acknowledge(message))
            .await;
    }

    pub(super) fn replies(&self) -> &Replies {
        &self.shared.config.replies
    }
}
