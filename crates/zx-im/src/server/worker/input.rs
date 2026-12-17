//! 输入的接纳，以及不启动运行的上下文记录。

use zx_agent::Session;
use zx_agent::input::{Input, PendingInput};

use super::{AfterRun, Command, Heard, Incoming, Phase, Running, Worker, WorkerInput};
use crate::Addressee;
use crate::server::admission::Limit;
use crate::server::outlet::{Asked, said, unshown, with_notes};

impl Worker {
    pub(super) async fn input(&mut self, input: WorkerInput) {
        match input {
            WorkerInput::Message(incoming) => self.message(*incoming).await,
            WorkerInput::Decision { user, approval, choice } => self.decide(user, approval, choice).await,
        }
    }

    /// 机器人是否回答 `incoming`：消息 @ 了机器人（私聊消息都算），或者没有 @
    /// 任何人且来自机器人刚回答过的人。
    fn answers(&self, incoming: &Incoming) -> bool {
        match incoming.addressee {
            Addressee::Bot => true,
            Addressee::Nobody => self.answering.as_ref() == Some(&incoming.sender),
            Addressee::Others => false,
        }
    }

    async fn message(&mut self, incoming: Incoming) {
        let answer = self.answers(&incoming);
        if answer && let Some(command) = Command::parse(&incoming.text) {
            return match command {
                Command::Cancel => self.cancel().await,
                Command::New => self.renew().await,
                Command::Compact => self.compact().await,
            };
        }
        // 机器人要回答的消息会下载图片；其余消息只让模型读到图片的名字。
        let (images, notes) = if answer {
            self.out.images(&incoming.message, &incoming.images).await
        } else {
            (Vec::new(), incoming.images.iter().map(unshown).collect())
        };
        let text = with_notes(&incoming.text, &notes);
        let content = self.out.attributed(&incoming.sender, &text).await;
        let permit = match incoming.permit {
            Some(permit) => permit.resize(content.len()),
            None => self.budget.try_reserve(content.len()),
        };
        let Some(permit) = permit else {
            self.out.failed(Limit::Pending.refusal().into());
            // 机器人只记录的闲谈被拒绝时，不在对话里回复。
            if answer {
                self.out.post(self.out.replies().overloaded.clone()).await;
            }
            return;
        };
        let hold = (permit, incoming.receipt);
        if !answer {
            self.answering = None;
            self.heard.push(Heard {
                message: said(content),
                hold,
            });
            self.record_heard().await;
            return;
        }
        let input = Input::User {
            text: content,
            images,
            actor: Some(incoming.sender.0.clone()),
        };
        self.answering = Some(incoming.sender);
        let asked = Asked(PendingInput::held(input, hold));
        let taken = match &mut self.phase {
            // 被 `/cancel` 或 `/new` 停止的运行不再接收输入：现在的提问接下来运行。
            Phase::Running(Running {
                after: AfterRun::Cancel | AfterRun::Renew,
                asked: later,
                ..
            }) => {
                later.push(asked);
                true
            }
            Phase::Running(running) => {
                running.open.session.queues().steer(asked.0);
                true
            }
            Phase::Waiting(waiting) => {
                waiting.asked.push(asked);
                false
            }
            Phase::Idle { open, .. } => {
                let open = open.take();
                self.begin(open, vec![asked], Some(incoming.message.clone())).await;
                false
            }
        };
        // 插进运行，或留给下一次运行：无论哪种都会得到回答。
        if taken {
            self.out.acknowledge(&incoming.message).await;
        }
    }

    /// 对话持有会话时，把听到但未回答的消息写进会话。持有会话或在等名额的运行，
    /// 在下次打开或结束时写入它们；已释放的会话，或在对话持有期间自行关闭的会话，
    /// 会在有空闲运行名额时为它们重新打开，与运行时一样。还没有会话的对话（例如 @ 机器人的消息只是
    /// `/cancel`）丢弃它们：在能读线程的平台上，为下一次 @
    /// 新建的第一个会话会从当时线程里的内容开始，其中也包括它们。
    pub(super) async fn record_heard(&mut self) {
        if self.heard.is_empty() {
            return;
        }
        match &self.phase {
            Phase::Idle { open: Some(open), .. } if open.still_open() => {
                let session = open.session.clone();
                self.record_in(&session).await;
            }
            Phase::Idle { .. } if self.out.shared.session_of(&self.out.key).is_some() => {
                self.begin(None, Vec::new(), None).await;
            }
            // 丢弃它们会归还它们占用的预算份额，并把它们移出 backlog。
            Phase::Idle { .. } => self.heard.clear(),
            Phase::Waiting(_) | Phase::Running(_) => {}
        }
    }

    pub(super) async fn record_in(&mut self, session: &Session) {
        for Heard { message, hold } in std::mem::take(&mut self.heard) {
            if let Err(error) = session.append_custom_message(message).await {
                self.out.failed(format!("cannot record a message: {error}"));
            }
            // 已记录，或已报告未能记录：这条消息处理完毕。
            drop(hold);
        }
    }
}
