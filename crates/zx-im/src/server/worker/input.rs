//! 输入的接纳，以及不启动运行的上下文记录。

use zx_core::Session;
use zx_core::input::{Input, PendingInput};

use super::delivery::standing_prompt;
use super::{Command, Heard, Incoming, InputPermit, Phase, Worker, WorkerInput};
use crate::server::received::Receipt;
use crate::server::talk::{Asked, Asker, by, chosen_for, naming_nobody, said, said_meanwhile, unshown, with_notes};
use crate::server::trigger::{Trigger, TriggerKind};
use crate::{Addressee, Received, SenderKind};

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
        let standing = trigger.kind == TriggerKind::Standing;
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
            asker: Asker::Trigger(trigger.kind),
        };
        if !standing || !self.asked.iter().any(|waiting| waiting.is_of_the_source_of(&asked)) {
            self.ask(asked).await;
        }
    }

    /// 机器人要处理的 `message` 是谁在问：@ 了它的（私聊消息都算），以及在它参与过的线程里、没有 @ 任何人的人。
    /// 其余的只记下来，为 `None`：@ 了别人的、没 @ 它的机器人发的，以及还没有会话时说的。
    fn asker_of(&self, message: &Received) -> Option<Asker> {
        match (message.addressee, message.sender_kind) {
            (Addressee::Bot, _) if self.out.is_peer(&message.sender.0) => Some(Asker::Peer(message.sender.clone())),
            (Addressee::Bot, _) => Some(Asker::Person),
            (Addressee::Nobody, SenderKind::Person) if self.out.shared.session_of(&self.out.key).is_some() => {
                Some(Asker::Unnamed)
            }
            (Addressee::Nobody | Addressee::Others, _) => None,
        }
    }

    async fn message(&mut self, incoming: Incoming) {
        let Incoming {
            message,
            permit,
            receipt,
        } = incoming;
        let asker = self.asker_of(&message);
        // 命令由人写出来：同伴写的与选项总是消息。
        if asker.as_ref().is_some_and(Asker::is_person)
            && message.picked.is_none()
            && let Some(command) = Command::parse(&message.text)
        {
            return self.obey(command).await;
        }
        // 先让人看到消息收到了：读名字、图片与历史，打开会话，都可能要几秒。它们与运行都不等这个回执。
        let waiting = asker.as_ref().is_some_and(Asker::is_watching);
        let (out, asked) = (self.out.clone(), waiting.then(|| message.clone()));
        let acknowledge = async {
            match &asked {
                Some(pick) if pick.picked.is_some() => out.settle(pick).await,
                Some(asked) => out.acknowledge(&asked.reference()).await,
                None => {}
            }
        };
        tokio::join!(acknowledge, self.take_in(message, asker, (permit, receipt)));
    }

    /// 读出 `message` 中给模型看的内容，再回答提问的 `asker`；没有人提问时只记下来。
    async fn take_in(
        &mut self,
        message: Received,
        asker: Option<Asker>,
        (permit, mut receipt): (Option<InputPermit>, Receipt),
    ) {
        let posted = message.reference();
        let unnamed = asker == Some(Asker::Unnamed);
        let meanwhile = unnamed && matches!(&self.phase, Phase::Running(running) if running.takes(&Asker::Unnamed));
        let read = async {
            // 机器人要回答的消息会下载图片；其余消息只让模型读到图片的名字。
            let (images, mut notes) = if asker.is_some() {
                self.out.images(&posted, &message.images).await
            } else {
                (Vec::new(), message.images.iter().map(unshown).collect())
            };
            notes.extend(message.picked.as_ref().map(|picked| chosen_for(&picked.question)));
            notes.extend(unnamed.then(naming_nobody));
            notes.extend(meanwhile.then(said_meanwhile));
            let text = with_notes(&message.text, &notes);
            (images, self.out.attributed(&message.sender, &text).await)
        };
        let (images, content) = tokio::select! {
            // 慢的平台可能让几张图片各等满时限；停机时不等，消息随回执留在 backlog 里，下次启动再读。
            () = self.out.shared.stop.cancelled() => return,
            read = read => read,
        };
        receipt.left = self.left.clone();
        let hold = (permit, receipt);
        let Some(asker) = asker else {
            self.heard.push(Heard {
                message: said(content, Some(message.sender_kind)),
                hold,
            });
            self.record_heard().await;
            return;
        };
        let input = Input::User {
            text: content,
            images,
            actor: Some(message.sender.0),
        };
        let asked = Asked {
            input: PendingInput::held(input, hold),
            message: Some(posted),
            asker,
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
                let watched = self.watched();
                self.asked.push(asked);
                // 第一条有人看着的提问：此前没有说过在排队。
                if watched == 0 && self.watched() == 1 {
                    self.out.post(&self.out.replies().queued).await;
                }
            }
            Phase::Running(running) if running.takes(&asked.asker) => {
                running.open.session.queues().steer(asked.input);
                running.joined_by(asked.asker, &self.out).await;
            }
            // 被 `/cancel` 或 `/new` 停止的运行也不再接收输入：现在的提问接下来运行。
            Phase::Running(_) => self.asked.push(asked),
        }
    }

    /// 还没有运行的提问中，有没有人在等结果。
    pub(super) fn is_awaited(&self) -> bool {
        self.asked.iter().any(|asked| asked.asker.is_waiting())
    }

    /// 还没有运行的提问中，有人看着的条数。
    pub(super) fn watched(&self) -> usize {
        self.asked.iter().filter(|asked| asked.asker.is_watching()).count()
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
