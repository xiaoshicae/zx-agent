//! 笔记的工具：人让 agent 记住对整个聊天有效的约定。现有的笔记模型每次运行都看得到，所以没有列出它们的工具。
//!
//! - `remember`：记下一条，或改动已有的
//! - `forget`：删除一条

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_core::tools::{ToolContext, ToolOutput, TypedTool};

use super::asked_by_a_person;
use crate::server::Notes;
use crate::{ChatId, On};

pub(super) const REMEMBER: &str = "remember";
pub(super) const FORGET: &str = "forget";

/// 只有人能让它改动的东西（[`asked_by_a_person`]）。
const CHANGES: &str = "a note kept, changed or deleted";
/// 一条笔记最多多少个字符：一句话说清一件事；更长的每次运行都要读，该写进文档。
const MAX_CHARS: usize = 500;

/// 聊天 `chat` 的笔记。
#[derive(Clone)]
pub(super) struct OfChat {
    pub(super) notes: Arc<Notes>,
    pub(super) chat: On<ChatId>,
}

pub(super) struct Remember(pub(super) OfChat);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RememberArgs {
    text: String,
    id: Option<String>,
}

#[async_trait]
impl TypedTool for Remember {
    type Args = RememberArgs;

    fn name(&self) -> &str {
        REMEMBER
    }

    fn description(&self) -> String {
        "Keep a note for this chat. Use it when a person asks you to remember something, or tells you how things \
         are to be from now on: what not to report, who looks after what, a convention. Do not note what you found \
         out yourself, nor what matters only in this conversation. You read the notes of the chat in all its \
         conversations, and so does your regular work here. With id, replace that note. Afterwards tell people in a \
         few words what you noted."
            .into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": {
                    "type": "string",
                    "maxLength": MAX_CHARS,
                    "description": "One thing, complete on its own, in the language people use here.",
                },
                "id": {"type": "string", "description": "The note to replace; without it, a new one is kept."},
            },
            "required": ["text"],
            "additionalProperties": false,
        })
    }

    fn check(&self, RememberArgs { text, .. }: &RememberArgs) -> Result<(), String> {
        if text.trim().is_empty() || text.chars().count() > MAX_CHARS {
            return Err(format!("text does not have 1 to {MAX_CHARS} characters"));
        }
        Ok(())
    }

    async fn run(&self, RememberArgs { text, id }: RememberArgs, ctx: &ToolContext) -> Result<ToolOutput, String> {
        asked_by_a_person(ctx, CHANGES)?;
        // 每条占一行。
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let OfChat { notes, chat } = &self.0;
        let note = match id {
            Some(id) => notes.change(chat, &id, text).await?,
            None => notes.add(chat, text).await?,
        };
        Ok(ToolOutput::ok(format!("Noted {}: {}", note.id, note.text)))
    }
}

pub(super) struct Forget(pub(super) OfChat);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ForgetArgs {
    id: String,
}

#[async_trait]
impl TypedTool for Forget {
    type Args = ForgetArgs;

    fn name(&self) -> &str {
        FORGET
    }

    fn description(&self) -> String {
        "Delete a note of this chat for good, when a person says that it no longer holds.".into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"id": {"type": "string", "description": "The note to delete."}},
            "required": ["id"],
            "additionalProperties": false,
        })
    }

    async fn run(&self, ForgetArgs { id }: ForgetArgs, ctx: &ToolContext) -> Result<ToolOutput, String> {
        asked_by_a_person(ctx, CHANGES)?;
        let OfChat { notes, chat } = &self.0;
        let note = notes.delete(chat, &id).await?;
        Ok(ToolOutput::ok(format!("Deleted note {}: {}", note.id, note.text)))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tokio_util::sync::CancellationToken;
    use zx_core::tools::Tool;

    use super::*;
    use crate::MemoryBacklog;
    use crate::test_support::conversation;

    fn here() -> OfChat {
        OfChat {
            notes: Arc::new(Notes::new(Arc::new(MemoryBacklog::default()))),
            chat: conversation("t1").chat(),
        }
    }

    /// 在回应 `actor` 的运行里调用 `tool`。
    async fn call(tool: impl Tool, actor: &str, args: Value) -> Result<String, String> {
        let mut ctx = ToolContext::new(PathBuf::from("/w"), CancellationToken::new());
        ctx.actor = Some(actor.into());
        tool.execute(args, &ctx).await.map(|output| output.content)
    }

    #[tokio::test]
    async fn a_person_has_something_remembered_changed_and_forgotten() {
        let chat = here();
        let args = json!({"text": "search is for tests:\n  do not report it"});
        let noted = call(Remember(chat.clone()), "U1", args).await.unwrap();
        let (id, text) = noted.strip_prefix("Noted ").unwrap().split_once(": ").unwrap();
        assert_eq!(text, "search is for tests: do not report it");

        let args = json!({"text": "report search again", "id": id});
        let changed = call(Remember(chat.clone()), "U2", args).await.unwrap();
        assert_eq!(changed, format!("Noted {id}: report search again"));

        let forgotten = call(Forget(chat.clone()), "U2", json!({"id": id})).await.unwrap();
        assert_eq!(forgotten, format!("Deleted note {id}: report search again"));
        let again = call(Forget(chat), "U2", json!({"id": id})).await.unwrap_err();
        assert_eq!(again, format!("this chat has no note {id:?}"));
    }

    #[tokio::test]
    async fn what_cannot_be_noted_is_said_to_the_model() {
        let chat = here();
        for (actor, args, expected) in [
            (
                "trigger:routine:abc",
                json!({"text": "x"}),
                "only a person can have a note kept",
            ),
            ("U1", json!({"text": " "}), "does not have 1 to 500 characters"),
            (
                "U1",
                json!({"text": "x".repeat(MAX_CHARS + 1)}),
                "does not have 1 to 500 characters",
            ),
            ("U1", json!({"text": "x", "id": "abc"}), "this chat has no note \"abc\""),
        ] {
            let error = call(Remember(chat.clone()), actor, args).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }
}
