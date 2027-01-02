//! 几个模块的单元测试共用的东西：存储写出的文件名，backlog 中称呼一条消息的方式，以及一个假通道。

use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use zx_core::events::ApprovalResult;

use crate::{
    ApprovalCard, ApprovalId, Attachment, Backlog, ChatId, Destination, EventKey, ImChannel, ImError, Inlet, Kept,
    MessageRef, SessionKey, ThreadId, UserId,
};

/// `dir` 中的文件名，已排序。
pub(crate) fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Slack 聊天 `C1` 中的事件 `event`，按 backlog 的称呼方式。
pub(crate) fn event_key(event: &str) -> EventKey {
    EventKey {
        platform: "slack".into(),
        chat: ChatId("C1".into()),
        event: event.into(),
    }
}

/// Slack 聊天 `C1` 中线程 `thread` 的对话。
pub(crate) fn conversation(thread: &str) -> SessionKey {
    SessionKey {
        platform: "slack".into(),
        at: Destination {
            chat: ChatId("C1".into()),
            thread: Some(ThreadId(thread.into())),
        },
    }
}

/// 什么都存不下的 backlog。
pub(crate) struct Full;

#[async_trait]
impl Backlog for Full {
    async fn keep(&self, _key: &EventKey, _record: &str) -> Result<Kept, String> {
        Err("no space left on device".into())
    }

    async fn amend(&self, _key: &EventKey, _record: &str) -> Result<(), String> {
        Ok(())
    }

    async fn complete(&self, _key: &EventKey) -> Result<(), String> {
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<Result<(EventKey, String), String>>, String> {
        Ok(Vec::new())
    }
}

/// `platform` 的通道，保存发来的文件、提问与 @，或以 `refusal` 拒绝它们；文本与卡片一概不发。
pub(crate) struct Posting {
    pub(crate) platform: String,
    pub(crate) files: Mutex<Vec<(Destination, Attachment)>>,
    /// 在哪里问了什么，有哪些选项。
    pub(crate) questions: Mutex<Vec<(Destination, String, Vec<String>)>>,
    /// 发到哪里、@ 了谁、写了什么。
    pub(crate) mentions: Mutex<Vec<(Destination, UserId, String)>>,
    pub(crate) refusal: Option<String>,
}

/// Slack 的通道，什么都不拒绝。
impl Default for Posting {
    fn default() -> Self {
        Self {
            platform: "slack".into(),
            files: Mutex::default(),
            questions: Mutex::default(),
            mentions: Mutex::default(),
            refusal: None,
        }
    }
}

impl Posting {
    fn refused(&self) -> Result<(), ImError> {
        match &self.refusal {
            Some(refusal) => Err(ImError::Transport(refusal.clone())),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl ImChannel for Posting {
    fn platform(&self) -> &str {
        &self.platform
    }

    async fn run(&self, _inlet: Inlet) -> ImError {
        std::future::pending().await
    }

    async fn send(&self, _to: &Destination, _text: &str) -> Result<MessageRef, ImError> {
        Err(ImError::Transport("no text here".into()))
    }

    async fn update(&self, _posted: &MessageRef, _text: &str) -> Result<(), ImError> {
        Err(ImError::Transport("no text here".into()))
    }

    async fn send_card(
        &self,
        _to: &Destination,
        _id: &ApprovalId,
        _card: &ApprovalCard,
    ) -> Result<MessageRef, ImError> {
        Err(ImError::Transport("no card here".into()))
    }

    async fn close_card(
        &self,
        _posted: &MessageRef,
        _card: &ApprovalCard,
        _user: Option<&UserId>,
        _result: ApprovalResult,
    ) -> Result<(), ImError> {
        Err(ImError::Transport("no card here".into()))
    }

    async fn ask(&self, to: &Destination, question: &str, options: &[String]) -> Result<(), ImError> {
        self.refused()?;
        let asked = (to.clone(), question.to_string(), options.to_vec());
        self.questions.lock().unwrap().push(asked);
        Ok(())
    }

    async fn send_file(&self, to: &Destination, file: &Attachment) -> Result<(), ImError> {
        self.refused()?;
        self.files.lock().unwrap().push((to.clone(), file.clone()));
        Ok(())
    }

    async fn mention(&self, to: &Destination, user: &UserId, text: &str) -> Result<(), ImError> {
        self.refused()?;
        self.mentions
            .lock()
            .unwrap()
            .push((to.clone(), user.clone(), text.to_string()));
        Ok(())
    }
}
