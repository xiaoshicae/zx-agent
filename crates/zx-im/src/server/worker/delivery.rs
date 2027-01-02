//! 工作的内容怎样送出：先存进它在 backlog 中的记录再发，发出的划掉；发不出时过一会儿再试，
//! 停机打断的由下次启动接着送。

use zx_core::Session;

use super::outlet::Outlet;
use super::status::Steps;
use crate::server::ongoing::{Ending, Ongoing};
use crate::server::peers::mention;
use crate::server::talk::{Asker, NOTHING_NEW};
use crate::server::trigger::TriggerKind;
use crate::{Attachment, UserId};

/// 反复做的事向模型提的 `prompt`，加上什么时候不必说话。会话里有许多次之前的回答，模型会照着它们写，
/// 所以要说明格式以 agent 的说明为准，改了说明才会生效。
pub(super) fn standing_prompt(prompt: &str) -> String {
    format!(
        "{prompt}\n\nThis runs by itself, and nobody is waiting for the answer. Compare with what you found \
         before, if anything. When nothing has changed that somebody here should know, answer with exactly \
         {NOTHING_NEW}, and nothing is posted. Otherwise write a report as your instructions say a report is \
         written, from its first line on. They may be newer than your earlier answers here, so do not copy the form \
         of those."
    )
}

/// 太长、不适合以消息阅读的回答所发出的文件名。
const ANSWER_FILE: &str = "answer.md";

/// 一句话说给谁听。
enum Audience<'a> {
    /// 对话里的人。
    Conversation,
    /// 在等它的同伴：要 @ 它。
    Peer(&'a UserId),
    /// 整个聊天：反复做的事没有人在线程里等着看。
    Chat,
}

impl Outlet {
    /// `ongoing` 走过 `steps`，以 `ending` 结束：存下来，再送出；不必说的（[`Self::worth_telling`]）就此做完。
    pub(super) async fn deliver(&self, mut ongoing: Ongoing, ending: Ending, steps: &Steps) {
        let why = match &ending {
            Ending::Failed(why) => Some(why.clone()),
            _ => None,
        };
        let Some(ending) = self.worth_telling(&ongoing, ending) else {
            // 不在对话里说的失败，运维人员仍要知道原因。
            if let Some(why) = why {
                self.failed(why);
            }
            self.close_status(&mut ongoing, steps, true).await;
            return ongoing.complete(&self.shared).await;
        };
        ongoing.unsent.push(ending);
        ongoing.ended = true;
        ongoing.amend(&self.shared).await;
        self.hand_over(ongoing, steps).await;
    }

    /// `ongoing` 的 `ending` 中要在对话里说的。模型认为不必说时，除了点名问的人与同伴，都不说。没点名的，没做成时
    /// 只在别人看到它动手之后才说；反复做的事接连失败时只说第一次：每次都说，很快就没有人看。
    fn worth_telling(&self, ongoing: &Ongoing, ending: Ending) -> Option<Ending> {
        let nothing_new = matches!(&ending, Ending::Answer(answer) if answer == NOTHING_NEW);
        let failed = !matches!(ending, Ending::Answer(_) | Ending::Quiet);
        let tell = match &ongoing.asker {
            Asker::Person | Asker::Peer(_) | Asker::Trigger(TriggerKind::Event | TriggerKind::CheckBack)
                if nothing_new =>
            {
                return Some(Ending::Notice(self.replies().no_answer.clone()));
            }
            Asker::Person | Asker::Peer(_) | Asker::Trigger(TriggerKind::Event | TriggerKind::CheckBack) => true,
            Asker::Unnamed => !nothing_new && (!failed || ongoing.status.is_some()),
            Asker::Trigger(TriggerKind::Standing) => {
                let failed_before = self.shared.note_failing(&self.key, failed);
                !nothing_new && !(failed && failed_before)
            }
        };
        tell.then_some(ending)
    }

    /// 送出已经结束的 `ongoing` 还没送出的内容，收起它的状态卡片，它从此不在 backlog 里。发不出时过一会儿再试，
    /// 这期间对话不做别的：平台不收消息，做了也送不出；几次都发不出时放弃，并报告给运维人员。
    /// 进程恰在送出与划掉之间结束时，下次启动再送一次：重复好过丢掉。
    pub(super) async fn hand_over(&self, mut ongoing: Ongoing, steps: &Steps) {
        let answered = matches!(ongoing.unsent.last(), Some(Ending::Answer(_) | Ending::Quiet));
        let mut failures = 0;
        while !self.send_unsent(&mut ongoing, steps).await {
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
        self.close_status(&mut ongoing, steps, answered).await;
        ongoing.complete(&self.shared).await;
    }

    /// 依次送出 `ongoing` 还没送出的内容，送出的划掉；有送不出的时停在那里，返回 false。
    pub(super) async fn send_unsent(&self, ongoing: &mut Ongoing, steps: &Steps) -> bool {
        while let Some(ending) = ongoing.unsent.first().cloned() {
            // 提问的同伴等的是最后的回答。
            let last = ongoing.ended && ongoing.unsent.len() == 1;
            let audience = match &ongoing.asker {
                Asker::Peer(peer) if last => Audience::Peer(peer),
                Asker::Trigger(TriggerKind::Standing) => Audience::Chat,
                Asker::Peer(_)
                | Asker::Person
                | Asker::Unnamed
                | Asker::Trigger(TriggerKind::Event | TriggerKind::CheckBack) => Audience::Conversation,
            };
            let sent = match ending {
                Ending::Answer(answer) => self.answer(answer, &audience).await,
                Ending::Notice(text) => self.notice(text).await,
                Ending::Failed(why) => self.failure(why, &audience).await,
                Ending::Quiet => Ok(()),
                Ending::Cancelled => {
                    let text = &self.replies().cancelled;
                    if self.halt_status(ongoing, steps, text).await {
                        ongoing.status = None;
                        Ok(())
                    } else {
                        self.notice(text.clone()).await
                    }
                }
            };
            if let Err(rest) = sent {
                ongoing.unsent[0] = rest;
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
        self.deliver(ongoing, notice, &Steps::none()).await;
    }

    /// 停机打断了 `session` 中走过 `steps` 的 `ongoing`，它留在 backlog 里，下次启动接着做：让状态卡片说明这一点
    /// （[`Replies::stopped`](crate::server::Replies::stopped)）；没有人知道它在做的不说。
    /// 提示词还没写进会话的没有可以接着做的，就此放弃。
    pub(super) async fn pause(&self, ongoing: Ongoing, steps: &Steps, session: &Session) {
        if !ongoing.has_begun(session) {
            return self.give_up(ongoing).await;
        }
        if !ongoing.is_seen() {
            return;
        }
        let text = &self.replies().stopped;
        if ongoing.status.is_none() {
            self.post(text).await;
        } else {
            // 换不了时不另发：卡片仍说工作还在进行，下次启动会接着用它。
            self.halt_status(&ongoing, steps, text).await;
        }
    }

    /// 早先的进程在 `ongoing` 的提示词写进会话之前就结束了：提问还在 backlog 里，接下来就重新回答，
    /// 它的状态卡片没有用了。
    pub(super) async fn forget(&self, mut ongoing: Ongoing) {
        self.close_status(&mut ongoing, &Steps::none(), true).await;
        ongoing.complete(&self.shared).await;
    }

    /// 向 `audience` 发出 `answer`。给同伴的不管多长都以文本发出，因为它打不开附件。没有全部发出时，返回其余的。
    async fn answer(&self, answer: String, audience: &Audience<'_>) -> Result<(), Ending> {
        let long = answer.chars().count() > self.shared.config.long_answer_chars.get();
        if long && !matches!(audience, Audience::Peer(_)) && self.attach(&answer).await {
            return self.notice(self.replies().answer_attached.clone()).await;
        }
        let rest = match audience {
            Audience::Conversation => self.post_all(&answer).await,
            Audience::Chat => self.announce_all(&answer).await,
            Audience::Peer(peer) => self.answer_peer(peer, &answer).await,
        };
        match rest {
            "" => Ok(()),
            rest => Err(Ending::Answer(rest.to_string())),
        }
    }

    /// 说明工作失败了，原因是 `why`；一张卡片放得下时，给人一个“重试”。反复做的事到时候自己会再做，不给。
    /// 没有全部发出时，返回其余的。
    async fn failure(&self, why: String, audience: &Audience<'_>) -> Result<(), Ending> {
        let fits_a_card = self.channel.split(&why).1.is_empty();
        let rest = match audience {
            Audience::Chat => self.announce_all(&why).await,
            Audience::Conversation | Audience::Peer(_) if fits_a_card => {
                let retry = [self.replies().retry.clone()];
                let ask = self.channel.ask(&self.key.at, &why, &retry);
                let asked = self.shared.bounded(Some(&self.key), "post", ask).await;
                if asked.is_some() { "" } else { &why }
            }
            Audience::Conversation | Audience::Peer(_) => self.post_all(&why).await,
        };
        match rest {
            "" => Ok(()),
            rest => Err(Ending::Failed(rest.to_string())),
        }
    }

    /// 发出 `text`。没有全部发出时，返回其余的。
    async fn notice(&self, text: String) -> Result<(), Ending> {
        match self.post_all(&text).await {
            "" => Ok(()),
            rest => Err(Ending::Notice(rest.to_string())),
        }
    }

    /// 把太长、不适合以消息阅读的 `answer` 以 Markdown 文件发出；没有发出时为 false，并报告给运维人员。
    async fn attach(&self, answer: &str) -> bool {
        let file = Attachment {
            name: ANSWER_FILE.into(),
            bytes: answer.as_bytes().to_vec(),
        };
        let act = format!("post the answer as {ANSWER_FILE}");
        let sent = self.channel.send_file(&self.key.at, &file);
        self.shared.bounded(Some(&self.key), &act, sent).await.is_some()
    }

    /// 发出 `answer` 并 @ 在等它的同伴 `peer`，@ 不成时不再 @，这样人至少看得到。返回没发出的部分；
    /// 失败会报告给运维人员。
    async fn answer_peer<'t>(&self, peer: &UserId, answer: &'t str) -> &'t str {
        let act = format!("mention {peer}");
        match mention(self.channel.as_ref(), &self.key.at, peer, &act, answer).await {
            Ok(()) => "",
            Err((error, rest)) => {
                self.failed(error);
                self.post_all(rest).await
            }
        }
    }
}
