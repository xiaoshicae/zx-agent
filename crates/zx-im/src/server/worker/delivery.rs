//! 工作的内容怎样送出：先存进它在 backlog 中的记录再发，发出的划掉；发不出时过一会儿再试，
//! 停机打断的由下次启动接着送。

use zx_core::Session;

use super::outlet::Outlet;
use crate::server::ongoing::{Ending, Ongoing, Status};
use crate::server::peers::mention;
use crate::server::talk::Asker;
use crate::{Attachment, MessageRef, UserId};

/// 反复做的事没有新内容时，模型照约定写的回答（[`standing_prompt`]）：什么也不发。
pub(super) const NOTHING_NEW: &str = "NOTHING_NEW";

/// 反复做的事向模型提的 `prompt`，加上什么时候不必说话。
pub(super) fn standing_prompt(prompt: &str) -> String {
    format!(
        "{prompt}\n\nThis runs by itself, and nobody is waiting for the answer. Compare with what you found \
         before, if anything. When nothing has changed that somebody here should know, answer with exactly \
         {NOTHING_NEW}, and nothing is posted. Otherwise start with what changed."
    )
}

/// 太长、不适合以消息阅读的回答所发出的文件名。
const ANSWER_FILE: &str = "answer.md";

/// 没送出的部分，以及再送时状态消息的样子。
struct Unsent {
    ending: Ending,
    status: Status,
}

impl Outlet {
    /// `ongoing` 以 `ending` 结束：存下来，再送出；不必说的（[`Self::worth_telling`]）就此做完。
    pub(super) async fn deliver(&self, mut ongoing: Ongoing, ending: Ending) {
        let Some(ending) = self.worth_telling(&ongoing.asker, ending) else {
            return ongoing.complete(&self.shared).await;
        };
        ongoing.unsent.push(ending);
        ongoing.ended = true;
        ongoing.amend(&self.shared).await;
        self.hand_over(ongoing).await;
    }

    /// `ending` 中要在对话里说的。反复做的事没有新内容时不说，接连失败时只说第一次：每次都说，很快就没有人看。
    /// 人或同伴在等的，总要说。
    fn worth_telling(&self, asker: &Asker, ending: Ending) -> Option<Ending> {
        let nothing_new = matches!(&ending, Ending::Answer(answer) if answer == NOTHING_NEW);
        if !asker.is_standing() {
            let notice = || Ending::Notice(self.replies().no_answer.clone());
            return Some(if nothing_new { notice() } else { ending });
        }
        let failed = matches!(ending, Ending::Notice(_));
        let failed_before = self.shared.note_failing(&self.key, failed);
        (!nothing_new && !(failed && failed_before)).then_some(ending)
    }

    /// 送出已经结束的 `ongoing` 还没送出的内容，它从此不在 backlog 里。发不出时过一会儿再试，
    /// 这期间对话不做别的：平台不收消息，做了也送不出；几次都发不出时放弃，并报告给运维人员。
    /// 进程恰在送出与划掉之间结束时，下次启动再送一次：重复好过丢掉。
    pub(super) async fn hand_over(&self, mut ongoing: Ongoing) {
        let mut failures = 0;
        while !self.send_unsent(&mut ongoing).await {
            ongoing.amend(&self.shared).await;
            failures += 1;
            if !self.shared.again_after(failures).await {
                if self.shared.stop.is_cancelled() {
                    return;
                }
                self.failed(format!(
                    "gave up delivering the end of the work after {failures} attempts"
                ));
                break;
            }
        }
        ongoing.complete(&self.shared).await;
    }

    /// 依次送出 `ongoing` 还没送出的内容，送出的划掉；有送不出的时停在那里，返回 false。
    pub(super) async fn send_unsent(&self, ongoing: &mut Ongoing) -> bool {
        while let Some(ending) = ongoing.unsent.first().cloned() {
            // 提问的同伴等的是最后的回答。
            let last = ongoing.ended && ongoing.unsent.len() == 1;
            let peer = match &ongoing.asker {
                Asker::Peer(peer) if last => Some(peer),
                Asker::Peer(_) | Asker::Person | Asker::Trigger { .. } => None,
            };
            let status = std::mem::take(&mut ongoing.status);
            if let Err(Unsent { ending, status }) = self.end(ending, status, peer).await {
                ongoing.unsent[0] = ending;
                ongoing.status = status;
                return false;
            }
            ongoing.unsent.remove(0);
        }
        true
    }

    /// 不再接着做 `ongoing`，也不再送出它剩下的内容，并在对话中说明
    /// （[`Replies::interrupted`](crate::server::Replies::interrupted)）。
    pub(in crate::server) async fn give_up(&self, mut ongoing: Ongoing) {
        ongoing.unsent.clear();
        let notice = Ending::Notice(self.replies().interrupted.clone());
        self.deliver(ongoing, notice).await;
    }

    /// 停机打断了 `session` 中的 `ongoing`，它留在 backlog 里，下次启动接着做：让状态说明这一点
    /// （[`Replies::stopped`](crate::server::Replies::stopped)）；反复做的事没有状态，也不说。
    /// 提示词还没写进会话的没有可以接着做的，就此放弃。
    pub(super) async fn pause(&self, ongoing: Ongoing, session: &Session) {
        if !ongoing.has_begun(session) {
            return self.give_up(ongoing).await;
        }
        if ongoing.asker.is_standing() {
            return;
        }
        let text = &self.replies().stopped;
        match ongoing.status.posted() {
            // 换不了时不另发：状态仍说工作还在进行，下次启动会接着用它。
            Some(posted) => drop(self.edit(posted, text).await),
            None => drop(self.post(text).await),
        }
    }

    /// 早先的进程在 `ongoing` 的提示词写进会话之前就结束了：提问还在 backlog 里，接下来就在下面重新回答，
    /// 状态说明这一点（[`Replies::answer_below`](crate::server::Replies::answer_below)）。
    pub(super) async fn repeat_below(&self, ongoing: Ongoing) {
        if let Some(posted) = ongoing.status.posted() {
            self.edit(posted, &self.replies().answer_below).await;
        }
        ongoing.complete(&self.shared).await;
    }

    /// 把 `ending` 放到 `status` 所在的位置；若是回答，且状态已被卡片盖住，或对话里可能有同伴，
    /// 则另发在下面：同伴听不到对消息的改动。没有发过状态时单独发出。
    ///
    /// 同伴 `peer` 在等的回答 @ 它，不管多长都以文本发出，因为它打不开附件。
    async fn end(&self, ending: Ending, status: Status, peer: Option<&UserId>) -> Result<(), Unsent> {
        let long = |answer: &str| answer.chars().count() > self.shared.config.long_answer_chars.get();
        let ending = match ending {
            Ending::Answer(answer) if peer.is_none() && long(&answer) => self.attach(answer).await,
            ending => ending,
        };
        let below = peer.is_some() || self.among_peers() || matches!(status, Status::Covered(_));
        let (rest, status) = match (&ending, status.posted()) {
            (Ending::Answer(answer), Some(posted)) if below => self.answer_below(posted, answer, &status, peer).await,
            (Ending::Answer(text) | Ending::Notice(text), Some(posted)) => self.in_place(posted, text, &status).await,
            (Ending::Answer(answer), None) => (self.post_answer(answer, peer).await, Status::Missing),
            (Ending::Notice(text), None) => (self.post_all(text).await, Status::Missing),
        };
        if rest.is_empty() {
            return Ok(());
        }
        let ending = match &ending {
            Ending::Answer(_) => Ending::Answer(rest.to_string()),
            Ending::Notice(_) => Ending::Notice(rest.to_string()),
        };
        Err(Unsent { ending, status })
    }

    /// 对话里可能有同伴：它是一个线程，所在的平台上有同伴。
    fn among_peers(&self) -> bool {
        self.key.at.thread.is_some() && self.shared.has_peers(&self.key.platform)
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

    /// 用 `text` 替换状态 `status` 的消息 `posted`。返回没发出的部分，以及再发时状态的样子：
    /// 发出了开头时它已经用掉，其余的接在后面。
    async fn in_place<'t>(&self, posted: &MessageRef, text: &'t str, status: &Status) -> (&'t str, Status) {
        let rest = self.replace(posted, text).await;
        let untouched = rest.len() == text.len();
        (rest, if untouched { status.clone() } else { Status::Missing })
    }

    /// 把 `answer` 另发在状态 `status` 的消息 `posted` 与其后的内容下面，并让状态说明这一点。
    /// 一点也发不出时改为替换状态。返回的与 [`in_place`](Self::in_place) 相同。
    async fn answer_below<'t>(
        &self,
        posted: &MessageRef,
        answer: &'t str,
        status: &Status,
        peer: Option<&UserId>,
    ) -> (&'t str, Status) {
        let rest = self.post_answer(answer, peer).await;
        if rest.is_empty() {
            // 换不了时不另发：那句话会落到回答下面。
            self.edit(posted, &self.replies().answer_below).await;
        } else if rest.len() == answer.len() {
            // 回答占据状态的位置，在卡片上面，总比哪里都没有好。
            return self.in_place(posted, answer, status).await;
        }
        (rest, status.clone())
    }

    /// 单独发出 `answer`，同伴 `peer` 在等它时 @ 它。返回没发出的部分；失败会报告给运维人员。
    async fn post_answer<'t>(&self, answer: &'t str, peer: Option<&UserId>) -> &'t str {
        let Some(peer) = peer else {
            return self.post_all(answer).await;
        };
        let act = format!("mention {peer}");
        match mention(self.channel.as_ref(), &self.key.at, peer, &act, answer).await {
            Ok(()) => "",
            Err((error, rest)) => {
                self.failed(error);
                rest
            }
        }
    }
}
