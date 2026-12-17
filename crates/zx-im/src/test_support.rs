//! 几个模块的单元测试共用的东西：存储写出的文件名，以及 backlog 中称呼一条消息的方式。

use std::path::Path;

use crate::{ChatId, MessageId, MessageKey};

/// `dir` 中的文件名，已排序。
pub(crate) fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Slack 聊天 `C1` 中的消息 `message`，按 backlog 的称呼方式。
pub(crate) fn message_key(message: &str) -> MessageKey {
    MessageKey {
        platform: "slack".into(),
        chat: ChatId("C1".into()),
        message: MessageId(message.into()),
    }
}
