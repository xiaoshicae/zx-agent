//! 对话的工具的单元测试共用的通道、对话与同伴。

use std::sync::Mutex;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::{
    Attachment, ChatId, Destination, ImChannel, ImError, Inlet, MessageRef, Peer, Post, Replacement, ThreadId, UserId,
};

/// 平台 slack 的通道，把发来的文件与 @ 保存下来，或以 `refusal` 拒绝它们。
#[derive(Default)]
pub(super) struct Posting {
    pub(super) files: Mutex<Vec<(Destination, Attachment)>>,
    /// 发到哪里、@ 了谁、写了什么。
    pub(super) mentions: Mutex<Vec<(Destination, UserId, String)>>,
    pub(super) refusal: Option<String>,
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
        "slack"
    }

    async fn run(&self, _inlet: Inlet, _cancel: &CancellationToken) -> Result<(), ImError> {
        Ok(())
    }

    async fn send(&self, _to: &Destination, _message: &Post) -> Result<MessageRef, ImError> {
        Err(ImError::Transport("no text here".into()))
    }

    async fn update(&self, _posted: &MessageRef, _replacement: &Replacement) -> Result<(), ImError> {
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

/// slack:C1 的线程 t1。
pub(super) fn thread() -> Destination {
    Destination {
        chat: ChatId("C1".into()),
        thread: Some(ThreadId("t1".into())),
    }
}

/// slack 上用户为 `user`、名为 `name` 的同伴。
pub(super) fn peer(user: &str, name: &str) -> Peer {
    Peer {
        platform: "slack".into(),
        user: UserId(user.into()),
        name: name.into(),
        description: format!("the work of the {name}"),
    }
}
