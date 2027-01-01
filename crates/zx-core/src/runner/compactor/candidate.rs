//! 一份摘要读取与保留什么：在记录或请求任何东西之前，从会话当前的投影中选出。

use anyhow::{Result, ensure};

use crate::ai::{Message, UserMessageKind};
use crate::compaction::{MAX_SOURCE_BYTES, context_bytes, estimated_tokens, message_bytes};
use crate::transcript::{ProjectedMessage, Transcript, summary_input};

/// 一份摘要读取与保留什么。
pub(super) struct Candidate {
    pub(super) first_kept_entry_id: String,
    /// 边界在最新输入（[`is_input`]）之后时的最新输入：它按原样保留在上下文中。
    pub(super) kept_input_entry_id: Option<String>,
    /// 边界之前的记录：摘要代替它们，事实可以引用它们。
    pub(super) source_ids: Vec<String>,
    /// 摘要读取的内容，给宿主的摘要器。
    pub(super) reading: Vec<ProjectedMessage>,
    /// 同一内容写成的摘要请求的输入。
    pub(super) input: String,
    /// 摘要之后的上下文大小，不含摘要本身：system 消息、按原样保留的输入与边界之后的消息。
    pub(super) kept_bytes: usize,
}

impl Candidate {
    /// 从 `transcript` 中选出，近期消息保留 `keep_recent_bytes`。没有足够旧的内容可摘要，
    /// 或最近的摘要已经涵盖时为 `None`；要读取的内容超出界限，或保留的内容已经到了 `trigger` 时返回错误。
    pub(super) fn choose(
        transcript: &Transcript,
        keep_recent_bytes: usize,
        trigger: Option<u64>,
    ) -> Result<Option<Self>> {
        let raw = transcript.raw_projection();
        let Some(last_input) = raw.iter().rposition(|item| is_input(&item.message)) else {
            return Ok(None);
        };
        // 有输入，所以尾部至少保留一条消息，`raw[cut]` 存在。
        let cut = kept_from(&raw, keep_recent_bytes)?;
        // 在中间被摘要的工作，其输入按发送时的样子保留。
        let kept_input_index = (cut > last_input).then_some(last_input);
        // 边界之前、不保留在上下文中的消息；一条都没有时没有可摘要的。
        let summarized = |&(index, item): &(usize, &ProjectedMessage)| {
            index < cut && !matches!(item.message, Message::System(_)) && Some(index) != kept_input_index
        };
        if !raw.iter().enumerate().any(|item| summarized(&item)) {
            return Ok(None);
        }
        // 按记录顺序：之后的修正可能省略最近摘要边界处的消息。
        if let Some(previous) = transcript.latest_compaction_boundary() {
            let path = transcript.branch_path();
            let position = |id: &str| path.iter().position(|entry| entry.id == id);
            if position(&raw[cut].entry_id) <= position(previous) {
                return Ok(None);
            }
        }
        let first_kept = &raw[cut].entry_id;
        let reading = transcript.summary_reading(transcript.leaf_id(), first_kept)?;
        let input = summary_input(&reading)?;
        // 界限针对的是请求会发送的内容，不论由谁做摘要。
        ensure!(
            input.len() <= MAX_SOURCE_BYTES,
            "summary source exceeds {MAX_SOURCE_BYTES} bytes; start a new session"
        );
        let kept = raw.iter().enumerate().filter(|item| !summarized(item));
        let kept_bytes = context_bytes(kept.map(|(_, item)| &item.message))?;
        // 摘要保留的内容已经到了触发点：没有摘要能帮上忙，所以不请求摘要。
        ensure!(
            trigger.is_none_or(|trigger| estimated_tokens(kept_bytes) < trigger),
            "kept system messages and latest input already exceed trigger_tokens; raise it or start a new session"
        );
        Ok(Some(Self {
            first_kept_entry_id: first_kept.clone(),
            kept_input_entry_id: kept_input_index.map(|index| raw[index].entry_id.clone()),
            source_ids: raw[..cut].iter().map(|item| item.entry_id.clone()).collect(),
            reading,
            input,
            kept_bytes,
        }))
    }
}

/// `message` 是否是模型要回应的输入。请模型接着写完回答的话不是：它只说“继续”，
/// 要做什么写在它之前的输入里。
fn is_input(message: &Message) -> bool {
    message
        .user_kind()
        .is_some_and(|kind| kind != UserMessageKind::ContinueAnswer)
}

/// 保留的尾部从 `raw` 的哪里开始：在 `keep_recent_bytes` 之内的最近消息，且从不落在调用与其结果之间。
/// 它可以在最新输入之后：最新输入以来有很多次工具调用的工作，会被摘要到只剩最近的几次。
fn kept_from(raw: &[ProjectedMessage], keep_recent_bytes: usize) -> Result<usize> {
    let mut bytes = 0usize;
    let mut cut = raw.len();
    for (index, item) in raw.iter().enumerate().rev() {
        if matches!(item.message, Message::System(_)) {
            continue;
        }
        let next_bytes = bytes.saturating_add(message_bytes(&item.message)?);
        // 过大的旧消息归入摘要的来源，而不是迫使整个前缀都进入保留的尾部。始终至少保留一条。
        if cut < raw.len() && next_bytes > keep_recent_bytes {
            break;
        }
        bytes = next_bytes;
        cut = index;
        if bytes >= keep_recent_bytes {
            break;
        }
    }
    while cut > 0 && matches!(raw[cut].message, Message::ToolResult(_) | Message::System(_)) {
        cut -= 1;
    }
    Ok(cut)
}
