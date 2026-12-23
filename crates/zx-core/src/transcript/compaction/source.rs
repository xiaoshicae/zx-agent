//! 摘要读什么：边界之前的上下文；边界之前的记录，它的事实可以引用这些记录；
//! 以及摘要请求的两条消息，发送时与从会话记录还原时用同样的方式构造。

use anyhow::{Result, anyhow, ensure};

use crate::ai::{Message, SystemMessage, SystemPrompt, UserMessage, UserMessageKind};
use crate::transcript::{ProjectedMessage, Transcript, as_text, drop_details};

/// 摘要请求的两条消息：`instructions` 作为系统提示词，`input` 作为用户消息。
pub(crate) fn summary_messages(
    instructions: &str,
    input: String,
    system_timestamp: u64,
    user_timestamp: u64,
) -> Vec<Message> {
    vec![
        Message::System(SystemMessage {
            sections: SystemPrompt::default().diff(&SystemPrompt::new(instructions)),
            timestamp: system_timestamp,
        }),
        Message::User(UserMessage {
            content: input,
            images: Vec::new(),
            timestamp: user_timestamp,
            kind: UserMessageKind::Prompt,
        }),
    ]
}

/// 摘要请求的内容：它读的 `records`，不带图片数据，文本表达不了图片。
pub(crate) fn summary_input(records: &[ProjectedMessage]) -> Result<String> {
    let in_text = |record: &ProjectedMessage| ProjectedMessage {
        entry_id: record.entry_id.clone(),
        message: as_text(&record.message).into_owned(),
    };
    Ok(serde_json::to_string(&records.iter().map(in_text).collect::<Vec<_>>())?)
}

impl Transcript {
    /// 在 `parent` 之后开始、从 `first_kept` 起保留的摘要读什么：
    /// 分支上 `first_kept` 之前的上下文，其中生效的摘要代替它替换掉的记录，这样新摘要沿用上一份摘
    /// 要，而不是重新读那些记录。不带工具结果的细节与用量。`first_kept` 不在这段上下文中时报错。
    pub(crate) fn summary_reading(&self, parent: Option<&str>, first_kept: &str) -> Result<Vec<ProjectedMessage>> {
        let mut context = self.projection_at(parent);
        let cut = context
            .iter()
            .position(|item| item.entry_id == first_kept)
            .ok_or_else(|| anyhow!("its first kept entry {first_kept} is not in the context of this branch"))?;
        context.truncate(cut);
        context.iter_mut().for_each(|item| drop_details(&mut item.message));
        Ok(context)
    }

    /// 在 `parent` 之后开始、从 `first_kept` 起保留的摘要，其边界之前的记录：
    /// 分支在 `first_kept` 之前投影出的内容，不计摘要。摘要代替这些记录，
    /// 它的事实可以引用其中任何一条。`first_kept` 不是这条分支上的消息、是 system 消息，
    /// 或会拆开一次工具交互时报错。
    pub(in crate::transcript) fn compaction_source(
        &self,
        parent: Option<&str>,
        first_kept: &str,
    ) -> Result<Vec<ProjectedMessage>> {
        let mut raw = Self::raw_projection_from(&self.branch_path_from(parent));
        let cut = raw
            .iter()
            .position(|item| item.entry_id == first_kept)
            .ok_or_else(|| anyhow!("its first kept entry {first_kept} is not a message of this branch"))?;
        ensure!(
            !matches!(raw[cut].message, Message::ToolResult(_) | Message::System(_)),
            "its boundary at {first_kept} would split a tool exchange or keep from a system message"
        );
        raw.truncate(cut);
        Ok(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::Image;

    #[test]
    fn a_summary_reads_the_media_type_of_an_image_not_its_data() {
        let image = Image {
            mime_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        };
        let records = [ProjectedMessage {
            entry_id: "a".into(),
            message: Message::user_with_images("look", vec![image]),
        }];

        let input = summary_input(&records).unwrap();

        assert!(
            input.contains(r#""images":[{"mimeType":"image/png","data":""}]"#),
            "{input}"
        );
        assert!(!input.contains("iVBORw0KGgo"), "{input}");
    }
}
