//! 模型对摘要请求的回答：流式接收时限制大小，再解析成摘要。

use std::collections::HashSet;

use anyhow::{Context, Result, bail, ensure};

use crate::ai::{AssistantMessage, ContentBlock, Delta, StopReason, ToolCall};
use crate::transcript::{CompactionSummary, MAX_SUMMARY_BYTES};

/// 摘要响应在回答之前可以带的推理。推理不属于摘要，所以不计入 `MAX_SUMMARY_BYTES`；这个单独的、
/// 更大的界限只用来截停不结束的推理。
const MAX_SUMMARY_REASONING_BYTES: usize = 1024 * 1024;

/// 把模型的回答当作记录 `sources` 的摘要，或说明它为什么不是。
pub(super) fn parse_answer(message: &AssistantMessage, sources: &[String]) -> Result<CompactionSummary> {
    let mut summary = match message.stop_reason {
        StopReason::Stop if message.tool_calls().next().is_none() => {
            serde_json::from_str::<CompactionSummary>(&message.text()).context("invalid summary JSON")?
        }
        StopReason::Stop => bail!("summary contains a tool call; tools are not permitted"),
        StopReason::Length => bail!("summary reached the output token limit"),
        StopReason::ToolUse => bail!("summary requested a tool call; tools are not permitted"),
        StopReason::Error | StopReason::Aborted => bail!("{}", message.failure_reason()),
    };
    drop_mistyped_references(&mut summary, sources);
    Ok(summary)
}

/// 引用了 `sources` 中记录的事实，只保留它对 `sources` 的引用。模型是手抄 ID 的，
/// 可能在正确的 ID 旁边抄错一个，不这样做就会让整份摘要作废。一条都没引用的事实原样留下，
/// 交给摘要的检查去拒绝：看不出它从哪里来。
fn drop_mistyped_references(summary: &mut CompactionSummary, sources: &[String]) {
    let sources: HashSet<&str> = sources.iter().map(String::as_str).collect();
    for fact in &mut summary.facts {
        if fact.source_entry_ids.iter().any(|id| sources.contains(id.as_str())) {
            fact.source_entry_ids.retain(|id| sources.contains(id.as_str()));
        }
    }
}

/// 摘要响应包含的内容，按上限的口径计数：回答的文本连同任何工具调用或错误消息计入
/// `MAX_SUMMARY_BYTES`，推理计入 `MAX_SUMMARY_REASONING_BYTES`。承载它们的编码不计：
/// 否则每个事件大约流式发送一个 token 的服务器，只发出一小部分文本就会达到上限。
#[derive(Default)]
pub(super) struct ResponseBytes {
    answer: usize,
    reasoning: usize,
}

impl ResponseBytes {
    /// 计入一个流式增量；超出上限时失败。
    pub(super) fn add(&mut self, delta: &Delta) -> Result<()> {
        match delta {
            Delta::Text { text } | Delta::ToolCallArgs { text, .. } => {
                self.answer = self.answer.saturating_add(text.len());
            }
            Delta::ToolCallStart { id, name } => {
                self.answer = self.answer.saturating_add(id.len()).saturating_add(name.len());
            }
            Delta::Thinking { text } => self.reasoning = self.reasoning.saturating_add(text.len()),
        }
        self.validate()
    }

    /// 计入最终消息的内容。
    pub(super) fn of(message: &AssistantMessage) -> Self {
        let mut bytes = Self::default();
        for block in &message.content {
            match block {
                ContentBlock::Text { text } => bytes.answer = bytes.answer.saturating_add(text.len()),
                ContentBlock::ToolCall(ToolCall {
                    id, name, arguments, ..
                }) => {
                    let call = id
                        .len()
                        .saturating_add(name.len())
                        .saturating_add(arguments.to_string().len());
                    bytes.answer = bytes.answer.saturating_add(call);
                }
                ContentBlock::Thinking { thinking, .. } => {
                    bytes.reasoning = bytes.reasoning.saturating_add(thinking.len());
                }
            }
        }
        // 失败的响应连同它的错误消息一起记录。
        if let Some(error) = &message.error_message {
            bytes.answer = bytes.answer.saturating_add(error.len());
        }
        bytes
    }

    /// 有计数超出上限时失败。
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.answer <= MAX_SUMMARY_BYTES,
            "summary text exceeds {MAX_SUMMARY_BYTES} bytes"
        );
        ensure!(
            self.reasoning <= MAX_SUMMARY_REASONING_BYTES,
            "summary reasoning exceeds {MAX_SUMMARY_REASONING_BYTES} bytes"
        );
        Ok(())
    }
}
