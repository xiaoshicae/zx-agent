//! 输入的接纳，以及不启动运行的上下文记录。

use zx_core::Session;
use zx_core::input::{Input, PendingInput};

use super::delivery::standing_prompt;
use super::{AfterRun, Command, Heard, Incoming, InputPermit, Phase, Worker, WorkerInput};
use crate::server::received::Receipt;
use crate::server::talk::{Asked, Asker, by, chosen_for, said, unshown, with_notes};
use crate::server::trigger::Trigger;
use crate::{Addressee, Received, UserId};

impl Worker {
    pub(super) async fn input(&mut self, input: WorkerInput) {
        match input {
            WorkerInput::Message(incoming) => self.message(*incoming).await,
            WorkerInput::Trigger { trigger, receipt } => self.triggered(&trigger, receipt).await,
            WorkerInput::Unfinished(ongoing) => self.go_on(*ongoing).await,
            WorkerInput::Decision { user, approval, choice } => self.decide(user, approval, choice).await,
            WorkerInput::Stop(work) => self.stop(&work).await,
        }
    }

    /// 回答 `trigger`。反复做的事上一次还在排队时，这一次并入它：丢弃回执就算处理了。
    async fn triggered(&mut self, trigger: &Trigger, mut receipt: Receipt) {
        receipt.left = self.left.clone();
        let standing = trigger.standing;
        let prompt = if standing {
            standing_prompt(&trigger.prompt)
        } else {
            trigger.prompt.clone()
        };
        let input = Input::User {
            text: by(&trigger.source, &prompt),
            images: Vec::new(),
            actor: Some(trigger.actor()),
        };
        let asked = Asked {
            input: PendingInput::held(input, receipt),
            message: None,
            asker: Asker::Trigger { standing },
        };
        if !standing || !self.asked.iter().any(|waiting| waiting.is_of_the_source_of(&asked)) {
            self.ask(asked).await;
        }
    }

    /// 机器人是否回答 `message`：它 @ 了机器人（私聊消息都算），或者没有 @
    /// 任何人且来自机器人刚回答过的人。
    fn answers(&self, message: &Received) -> bool {
        match message.addressee {
            Addressee::Bot => true,
            Addressee::Nobody => self.answering.as_ref() == Some(&message.sender),
            Addressee::Others => false,
        }
    }

    async fn message(&mut self, incoming: Incoming) {
        let Incoming {
            message,
            permit,
            receipt,
        } = incoming;
        let answer = self.answers(&message);
        let peer = self.out.is_peer(&message.sender.0).then(|| message.sender.clone());
        // 命令由人写出来：同伴写的与选项总是消息。
        if answer
            && peer.is_none()
            && message.picked.is_none()
            && let Some(command) = Command::parse(&message.text)
        {
            return self.obey(command).await;
        }
        // 先让人看到消息收到了：读名字、图片与历史，打开会话，都可能要几秒。它们与运行都不等这个回执。
        let (out, asked) = (self.out.clone(), answer.then(|| message.clone()));
        let acknowledge = async {
            match &asked {
                Some(pick) if pick.picked.is_some() => out.settle(pick).await,
                Some(asked) => out.acknowledge(&asked.reference()).await,
                None => {}
            }
        };
        tokio::join!(acknowledge, self.take_in(message, peer, (permit, receipt), answer));
    }

    /// 读出 `message` 中给模型看的内容，再回答它（`answer`），或只记下来；它来自同伴时是 `peer`。
    async fn take_in(
        &mut self,
        message: Received,
        peer: Option<UserId>,
        (permit, mut receipt): (Option<InputPermit>, Receipt),
        answer: bool,
    ) {
        let posted = message.reference();
        let read = async {
            // 机器人要回答的消息会下载图片；其余消息只让模型读到图片的名字。
            let (images, mut notes) = if answer {
                self.out.images(&posted, &message.images).await
            } else {
                (Vec::new(), message.images.iter().map(unshown).collect())
            };
            notes.extend(message.picked.as_ref().map(|picked| chosen_for(&picked.question)));
            let text = with_notes(&message.text, &notes);
            (images, self.out.attributed(&message.sender, &text).await)
        };
        let (images, content) = tokio::select! {
            // 慢的平台可能让几张图片各等满时限；停机时不等，消息随回执留在 backlog 里，下次启动再读。
            () = self.out.shared.stop.cancelled() => return,
            read = read => read,
        };
        receipt.left = self.left.clone();
        // 同伴说了什么，都不改变人的下一条消息是不是说给机器人的。
        if peer.is_none() {
            self.answering = answer.then(|| message.sender.clone());
        }
        let hold = (permit, receipt);
        if !answer {
            self.heard.push(Heard {
                message: said(content, Some(message.sender_kind)),
                hold,
            });
            self.record_heard().await;
            return;
        }
        let input = Input::User {
            text: content,
            images,
            actor: Some(message.sender.0),
        };
        let asked = Asked {
            input: PendingInput::held(input, hold),
            message: Some(posted),
            asker: peer.map_or(Asker::Person, Asker::Peer),
        };
        self.ask(asked).await;
    }

    /// 回答 `asked`：没有运行时现在就运行；进行中的运行把人的消息作为插话接收，
    /// 同伴的消息与触发等它结束后单独运行。
    async fn ask(&mut self, asked: Asked) {
        match &mut self.phase {
            Phase::Idle { open, .. } => {
                let open = open.take();
                self.asked.push(asked);
                self.begin(open).await;
            }
            Phase::Waiting { .. } => {
                let awaited = self.awaited();
                self.asked.push(asked);
                // 第一条有人等的提问：此前没有说过在排队。
                if awaited == 0 && self.awaited() == 1 {
                    self.out.post(&self.out.replies().queued).await;
                }
            }
            Phase::Running(running) if running.after == AfterRun::Continue && asked.asker == Asker::Person => {
                running.open.session.queues().steer(asked.input);
                running.joined_by_a_person(&self.out).await;
            }
            // 被 `/cancel` 或 `/new` 停止的运行也不再接收输入：现在的提问接下来运行。
            Phase::Running(_) => self.asked.push(asked),
        }
    }

    /// 还没有运行的提问中，有人或有来源在等回答的条数：反复做的事不算。
    pub(super) fn awaited(&self) -> usize {
        self.asked.iter().filter(|asked| !asked.asker.is_standing()).count()
    }

    /// 对话持有会话时，把听到但未回答的消息写进会话。持有会话或在等名额的运行，
    /// 在下次打开或结束时写入它们；已释放的会话，或在对话持有期间自行关闭的会话，
    /// 会在有空闲运行名额时为它们重新打开，与运行时一样。还没有会话的对话（例如 @ 机器人的消息只是
    /// `/cancel`）丢弃它们：在能读线程的平台上，为下一次 @ 新建的第一个会话会从当时线程里的内容开始，
    /// 其中也包括它们。
    pub(super) async fn record_heard(&mut self) {
        if self.heard.is_empty() {
            return;
        }
        match &mut self.phase {
            Phase::Idle { open: Some(open), .. } if open.still_open() => {
                let session = open.session.clone();
                self.record_in(&session).await;
            }
            Phase::Idle { open, .. } if self.out.shared.session_of(&self.out.key).is_some() => {
                // 自行关闭的会话在重新打开之前放掉：放掉它时按 ID 关闭。
                let open = open.take();
                self.begin(open).await;
            }
            // 丢弃它们会归还它们占用的预算份额，并把它们移出 backlog。
            Phase::Idle { .. } => self.heard.clear(),
            Phase::Waiting { .. } | Phase::Running(_) => {}
        }
    }

    pub(super) async fn record_in(&mut self, session: &Session) {
        for Heard { message, hold } in std::mem::take(&mut self.heard) {
            self.out.record(session, message).await;
            // 已记录，或已报告未能记录：这条消息处理完毕。
            drop(hold);
        }
    }
}
