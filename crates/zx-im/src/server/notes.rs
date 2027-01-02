//! 聊天的笔记（[`Notes`]）：人让 agent 记住的约定，例如什么不用报、什么归谁管。属于整个聊天，它的每个对话都读得到。
//!
//! 每次开始运行前，会话里没有笔记现在的样子时，就写进去一条；所以改动之后，开着的会话、常驻任务与重启后的都立即
//! 按新的来，摘要略去了也会补上。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use zx_ai::Message;
use zx_core::Session;
use zx_core::transcript::{CustomMessage, CustomType};

use super::chat_store::{ChatItem, ChatStore};
use crate::{Backlog, ChatId, On};

/// 写进会话的笔记的消息类型。
const NOTES_TYPE: &str = "im_notes";
/// 写进会话的笔记的第一行，由此找到上次写的。
const HEADING: &str = "[Notes of this chat. People here asked you to keep them, and they hold in all its conversations. This \
                       list replaces any above. Follow them without mentioning them.]";

/// 一条笔记。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Note {
    pub(crate) id: String,
    chat: On<ChatId>,
    pub(crate) text: String,
}

impl ChatItem for Note {
    const WHAT: &'static str = "note";
    /// 每次运行都要读全部的：再多就该写进文档或 skill。
    const MAX_IN_CHAT: usize = 30;

    fn id(&self) -> &str {
        &self.id
    }

    fn chat(&self) -> On<ChatId> {
        self.chat.clone()
    }
}

/// 服务端全部聊天的笔记（[`ServerConfig::notes`](crate::ServerConfig::notes)）。
/// 程序 `zx-im` 给每个对话的会话几个工具，人让 agent 用它们记下、改动与删除。
pub struct Notes(ChatStore<Note>);

impl Notes {
    /// 存在 `backlog` 中的笔记，它须与服务端的是同一个（[`ServerConfig::backlog`](crate::ServerConfig::backlog)）。
    /// 服务端启动时读出早先记下的。
    pub fn new(backlog: Arc<dyn Backlog>) -> Self {
        Self(ChatStore::new(backlog))
    }

    /// 在聊天 `chat` 里记下 `text`。错误写给模型看，下同。
    pub(crate) async fn add(&self, chat: &On<ChatId>, text: String) -> Result<Note, String> {
        let make = |id| Note {
            id,
            chat: chat.clone(),
            text,
        };
        self.0.add(chat, make).await
    }

    /// 把聊天 `chat` 里的笔记 `id` 换成 `text`。
    pub(crate) async fn change(&self, chat: &On<ChatId>, id: &str, text: String) -> Result<Note, String> {
        let change = |note: &mut Note| {
            note.text = text;
            Ok(())
        };
        self.0.change(chat, id, change).await
    }

    /// 删除聊天 `chat` 里的笔记 `id`，返回它原来的样子。
    pub(crate) async fn delete(&self, chat: &On<ChatId>, id: &str) -> Result<Note, String> {
        self.0.delete(chat, id).await
    }

    /// 登记早先的进程留在 backlog 里的 `note`。
    pub(super) async fn load(&self, note: Note) {
        self.0.load(note).await;
    }

    /// 要写进 `session` 的笔记：模型在那里看到的不是聊天 `chat` 的笔记现在的样子时。从来没有过笔记的不写。
    pub(super) async fn news(&self, chat: &On<ChatId>, session: &Session) -> Option<CustomMessage> {
        let notes = self.0.in_chat(chat).await;
        let lines: Vec<String> = notes
            .iter()
            .map(|note| format!("- {}: {}", note.id, note.text))
            .collect();
        let now = if lines.is_empty() {
            format!("{HEADING}\n(none)")
        } else {
            format!("{HEADING}\n{}", lines.join("\n"))
        };
        // 读不到记录的会话已经关闭：接下来的运行会失败，并说明原因。
        let seen = session
            .with_transcript(|transcript| last_seen(&transcript.messages()))
            .ok()?;
        let changed = match &seen {
            Some(seen) => *seen != now,
            None => !notes.is_empty(),
        };
        changed.then(|| CustomMessage {
            custom_type: CustomType::new(NOTES_TYPE).expect("the constant is not blank"),
            content: now,
            display: true,
            details: None,
        })
    }
}

/// 模型看得到的 `messages` 中，最后一次写进去的笔记。
fn last_seen(messages: &[Message]) -> Option<String> {
    messages.iter().rev().find_map(|message| match message {
        Message::User(user) => user.content.starts_with(HEADING).then(|| user.content.clone()),
        Message::System(_) | Message::Assistant(_) | Message::ToolResult(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use zx_ai::faux::FauxProvider;
    use zx_core::{Agent, SessionOptions};

    use super::*;
    use crate::MemoryBacklog;
    use crate::test_support::conversation;

    /// 把 `notes` 中聊天 `chat` 的新情况写进 `session`，返回写了什么。
    async fn brought(notes: &Notes, chat: &On<ChatId>, session: &Session) -> Option<String> {
        let news = notes.news(chat, session).await?;
        let content = news.content.clone();
        session.append_custom_message(news).await.unwrap();
        Some(content)
    }

    #[tokio::test]
    async fn a_session_is_told_the_notes_only_when_they_changed() {
        let notes = Notes::new(Arc::new(MemoryBacklog::default()));
        let chat = conversation("t1").chat();
        let agent = Agent::new(zx_testing::config(Arc::new(FauxProvider::new(Vec::new())), Vec::new())).unwrap();
        let session = agent
            .create_session(SessionOptions::new(PathBuf::from(".")))
            .await
            .unwrap();
        // 从来没有过笔记。
        assert_eq!(brought(&notes, &chat, &session).await, None);

        let id = notes.add(&chat, "search is for tests".into()).await.unwrap().id;
        let told = format!("{HEADING}\n- {id}: search is for tests");
        assert_eq!(brought(&notes, &chat, &session).await, Some(told));
        assert_eq!(brought(&notes, &chat, &session).await, None);

        notes.change(&chat, &id, "report search again".into()).await.unwrap();
        let told = format!("{HEADING}\n- {id}: report search again");
        assert_eq!(brought(&notes, &chat, &session).await, Some(told));

        notes.delete(&chat, &id).await.unwrap();
        assert_eq!(
            brought(&notes, &chat, &session).await,
            Some(format!("{HEADING}\n(none)"))
        );
        assert_eq!(brought(&notes, &chat, &session).await, None);
    }
}
