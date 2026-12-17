//! 运行进行中，读取运行的任务告诉对话 worker 的内容：运行请求的审批及其结束方式，
//! 以及运行接着继续的每个回答。

use std::sync::Arc;

use tokio::sync::mpsc;
use zx_agent::ai::{Message, StopReason};
use zx_agent::events::{Event, EventKind, RequestKind};

use super::approval::{ApprovalUpdate, approval_update};
use super::{ServerEvent, ServerSink, SessionKey};

/// 运行进行中 worker 得知的内容，按运行报告的顺序：全部经同一个通道传递，
/// 这样回答会先于在它之后到来的卡片发出。
pub(super) enum RunUpdate {
    Approval(ApprovalUpdate),
    /// 模型完成了这个回答，运行接着处理期间发进来的插话：worker 现在就发出它，
    /// 因为运行结束时只说最后一个回答。
    Answered(String),
}

/// 把它看到的运行情况转交给 worker：运行的审批，以及运行接着继续的每个回答。
pub(super) struct RunEvents {
    updates: mpsc::Sender<RunUpdate>,
    key: SessionKey,
    sink: Arc<dyn ServerSink>,
    /// 模型最后完成的回答，直到运行再次请求模型或结束。
    answer: Option<String>,
}

impl RunEvents {
    pub(super) fn new(updates: mpsc::Sender<RunUpdate>, key: SessionKey, sink: Arc<dyn ServerSink>) -> Self {
        Self {
            updates,
            key,
            sink,
            answer: None,
        }
    }

    /// 转交 `event` 告诉 worker 的内容：一次审批，或运行在一个回答之后再次请求模型。摘要请求不算：
    /// 在最后一个回答之后发出的摘要请求会让那个回答发两次，一次在这里，一次在运行结束时。
    pub(super) fn forward(&mut self, event: &Event) {
        if let EventKind::MessageEnd {
            message: Message::Assistant(message),
            ..
        } = &event.event
        {
            // 只算模型完成的回答：不算它在工具调用前写的内容，也不算在输出上限处被截断、
            // 由运行续写的部分。
            let text = message.text();
            self.answer = (message.stop_reason == StopReason::Stop && !text.trim().is_empty()).then_some(text);
        } else if let EventKind::RequestStart {
            kind: RequestKind::Task,
            ..
        } = &event.event
            && let Some(answer) = self.answer.take()
        {
            self.send(RunUpdate::Answered(answer.trim().to_string()));
        } else if let Some(update) = approval_update(event) {
            self.send(RunUpdate::Approval(update));
        }
    }

    fn send(&self, update: RunUpdate) {
        // 读取运行不能等 worker，worker 可能正在等运行。
        // 通道每次审批容纳两条更新（审批一次只问一个），每次模型请求至多一个回答；worker
        // 在其他步骤之间把它取空，所以预计不会填满。万一填满，某个请求会得不到卡片、
        // 在没人及时回答时结束，某张卡片会一直开着，或某个回答不会发出。通道关闭说明 worker
        // 已经结束：没人需要这条更新。
        match self.updates.try_send(update) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(update)) => {
                let error = match update {
                    RunUpdate::Approval(_) => "an approval update was dropped: its card is missing or stays open",
                    RunUpdate::Answered(_) => "an answer the run went on from was dropped: it is not posted",
                };
                self.sink.emit(&ServerEvent::Failed {
                    key: Some(self.key.clone()),
                    error: error.into(),
                });
            }
        }
    }
}
