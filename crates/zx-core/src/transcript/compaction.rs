//! 会话记录里的摘要：摘要包含什么、遵守哪些上限，摘要的开始、结果与失败的记录，以及新事实遵守的规
//! 则。
//!
//! - `records`：追加这些记录，以及每条记录在追加时与打开会话记录时通过的检查
//! - `source`：摘要读什么，以及发给它的请求消息
//! - `tests`，只在测试时编译：摘要的记录，以及它们对投影的影响

mod records;
mod source;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

pub(crate) use self::source::{summary_input, summary_messages};
use crate::ai::{AssistantMessage, Message, Usage, UserMessage, UserMessageKind};

/// 摘要序列化为 JSON 后的最大字节数。
pub const MAX_SUMMARY_BYTES: usize = 64 * 1024;

/// 一份摘要最多包含的事实、推断或计划条数。
pub const MAX_SUMMARY_STATEMENTS: usize = 128;

/// 每条事实只引用 `ids` 中的记录。
fn cite_only(facts: &[SummaryFact], ids: &[String]) -> Result<()> {
    let sources: HashSet<&str> = ids.iter().map(String::as_str).collect();
    for fact in facts {
        for id in &fact.source_entry_ids {
            ensure!(
                sources.contains(id.as_str()),
                "summary reference {id:?} is not in the source messages"
            );
        }
    }
    Ok(())
}

/// 模型给出的一条事实，带着它引用的来源消息条目。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SummaryFact {
    pub text: String,
    pub source_entry_ids: Vec<String>,
}

/// 对话的摘要：事实及其引用的记录、推断与计划。
///
/// 事实与模型的推断有意分开。引用会被校验，但这不证明模型的陈述能由来源推出。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CompactionSummary {
    pub facts: Vec<SummaryFact>,
    pub inferences: Vec<String>,
    pub plans: Vec<String>,
}

impl CompactionSummary {
    /// 记录 `ids` 的一份有效摘要：在上限之内，且每条事实都引用 `ids` 中的记录。
    pub(crate) fn validate(&self, ids: &[String]) -> Result<()> {
        self.validate_limits()?;
        cite_only(&self.facts, ids)
    }

    /// 每份摘要都遵守的界限：最多 [`MAX_SUMMARY_BYTES`]，每类陈述最多 [`MAX_SUMMARY_STATEMENTS`]
    /// 条，不能有空的，且每条事实至少引用一条记录。
    fn validate_limits(&self) -> Result<()> {
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_SUMMARY_BYTES,
            "summary exceeds {MAX_SUMMARY_BYTES} bytes"
        );
        ensure!(
            self.facts.len() <= MAX_SUMMARY_STATEMENTS
                && self.inferences.len() <= MAX_SUMMARY_STATEMENTS
                && self.plans.len() <= MAX_SUMMARY_STATEMENTS,
            "too many summary statements: {} facts, {} inferences, {} plans; at most {MAX_SUMMARY_STATEMENTS} of each",
            self.facts.len(),
            self.inferences.len(),
            self.plans.len()
        );
        ensure!(
            !self.facts.is_empty() || !self.inferences.is_empty() || !self.plans.is_empty(),
            "summary is empty"
        );
        for (index, fact) in self.facts.iter().enumerate() {
            ensure!(!fact.text.trim().is_empty(), "summary fact #{} is empty", index + 1);
            ensure!(
                !fact.source_entry_ids.is_empty(),
                "summary fact #{} has no sourceEntryIds",
                index + 1
            );
        }
        for (kind, statements) in [("inference", &self.inferences), ("plan", &self.plans)] {
            for (index, text) in statements.iter().enumerate() {
                ensure!(!text.trim().is_empty(), "summary {kind} #{} is empty", index + 1);
            }
        }
        Ok(())
    }

    /// 摘要作为一条用户消息，模型看到它代替它所替换的记录。文本只取决于摘要，
    /// 所以投影会重建出同样的消息。
    pub(crate) fn message(&self, timestamp: u64) -> Message {
        let mut text = String::from("<context_summary>\nEnvironment facts (source entry IDs):\n");
        for fact in &self.facts {
            text.push_str(&format!("- {} [{}]\n", fact.text, fact.source_entry_ids.join(", ")));
        }
        text.push_str("Inferences (not independently verified):\n");
        for inference in &self.inferences {
            text.push_str(&format!("- {inference}\n"));
        }
        text.push_str("Plans:\n");
        for plan in &self.plans {
            text.push_str(&format!("- {plan}\n"));
        }
        text.push_str("</context_summary>");
        Message::User(UserMessage {
            content: text,
            images: Vec::new(),
            timestamp,
            kind: UserMessageKind::Summary,
        })
    }
}

/// 谁来做一次摘要，由开始记录写明：JSON 里是一个 `request` 对象或一个 `summarizer` 名字。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SummarizedBy {
    /// 内核请求模型。这里只记录请求的说明（instructions）：请求读的是摘要开始时边界之前的上下文，
    /// 它的 provider、模型与输出上限在为这次请求记录的请求配置里
    /// （[`RequestConfig`](super::RequestConfig)）；
    /// 这些合在一起就能从会话记录还原请求
    /// （[`Transcript::replay_request`](super::Transcript::replay_request)）。
    Request { instructions: String },
    /// 宿主的摘要器，按名字。它怎样做出摘要不在会话记录里。
    Summarizer(String),
}

/// 一次摘要的开始：读什么、保留什么，以及由谁做摘要。
///
/// 在请求摘要之前写入并刷新到存储。因取消或进程故障而没有下文的摘要，对模型上下文没有影响。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionStartedEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: u64,
    /// 边界：摘要保留的第一条记录。结果记录不再重复它。
    pub first_kept_entry_id: String,
    /// 边界落在最新输入之后的内容中间时，边界之前的最新输入。摘要像读边界之前的每条记录一样读它；
    /// 它还会按发送时的样子保留在上下文中，位于摘要之前：被从中间截断的工作仍保留它所回应的请求。
    /// 边界在最新输入处或之前时没有这一项，此时最新输入本来就会保留。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_input_entry_id: Option<String>,
    /// 边界之前的记录，按分支顺序：摘要代替的就是它们，事实可以引用它们。摘要按上下文里的样子读它
    /// 们：生效中的上一份摘要代替它所替换的记录。
    pub source_entry_ids: Vec<String>,
    #[serde(flatten)]
    pub by: SummarizedBy,
    pub input_bytes: usize,
}

/// 一份成功的摘要；它在上下文中替换的记录仍留在会话记录里。它从哪里开始保留，
/// 记在它的开始记录里（[`CompactionStartedEntry::first_kept_entry_id`]），
/// `compaction_id` 指向那条开始记录。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: u64,
    /// 这条结果所对应的 [`CompactionStartedEntry`] 的 ID。
    pub compaction_id: String,
    pub summary: CompactionSummary,
    pub usage: Usage,
}

/// 失败或被取消的摘要，不进入模型上下文。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionFailedEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: u64,
    pub compaction_id: String,
    pub error: String,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<AssistantMessage>,
}

/// 摘要的开始记录记下什么，在请求摘要之前记下。
pub(crate) struct CompactionPlan {
    pub(crate) first_kept_entry_id: String,
    /// 见 [`CompactionStartedEntry::kept_input_entry_id`]。
    pub(crate) kept_input_entry_id: Option<String>,
    pub(crate) source_entry_ids: Vec<String>,
    pub(crate) by: SummarizedBy,
    pub(crate) input_bytes: usize,
}
