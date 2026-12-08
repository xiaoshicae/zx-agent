//! 由运行而不是 agent 循环负责的、
//! 有界且可审计的摘要（pi: coding-agent/src/core/compaction/compaction.ts）。
//!
//! [`Config`] 保存预算，[`Report`] 说明一次摘要花了多少、结果如何；`compactor` 对会话执行一次摘要，
//! `answer` 限制并解析模型的回答。自己做摘要的宿主给 agent 一个 [`Summarizer`]。

mod answer;
mod compactor;

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::Serialize;

pub(crate) use self::compactor::Compactor;
use crate::ai::{Message, ModelMeta, Usage};
use crate::guard::CancelSignal;
use crate::transcript::{CompactionSummary, ProjectedMessage, Transcript, as_text, image_count};

/// 一次摘要最多读取的字节数，按请求发送时的形式计。
pub const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;

/// [`Config::max_summary_tokens`] 最多可以设置的输出 token 数，它限制了一份摘要的费用。
pub const MAX_SUMMARY_TOKENS: u32 = 16_384;

/// 自动触发与摘要请求的预算。SDK 的默认配置没有自动触发；手动摘要仍使用其余的有界设置。
#[derive(Clone, Debug)]
pub struct Config {
    /// 触发自动摘要的序列化上下文字节数；`None` 关闭字节触发。
    pub trigger_bytes: Option<usize>,
    /// 上下文的估算 token 数（[`context_tokens`]）达到多少时运行自动摘要；`None` 关闭 token 触发。
    /// 任一触发条件都会运行一次摘要。
    pub trigger_tokens: Option<TokenTrigger>,
    /// 近期消息的预算。完整的最新输入与所有 system 消息都会保留。
    pub keep_recent_bytes: usize,
    /// 摘要请求的输出 token 预算，与任务请求无关。
    pub max_summary_tokens: u32,
    /// 整个摘要流的时间界限，包括 provider 挂起的情况。
    pub timeout: Duration,
}

/// 自动摘要的 token 触发条件。在每次任务请求之前，针对会话当时请求的模型检查。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenTrigger {
    /// 估算 token 数超过这个值时触发，不论模型。
    Above(u64),
    /// 超过模型的上下文窗口减去 `reserve_tokens`（pi: `shouldCompact`，
    /// `contextWindow - reserveTokens`）时触发，
    /// 窗口取 [`AgentConfig::models`](crate::AgentConfig::models) 为该模型给出的值，
    /// 这样换了模型的会话跟随新的窗口。窗口未知或不大于预留量，
    /// 或者触发点不会高于摘要保留的近期消息时，这个模型没有 token 触发。
    BelowWindow { reserve_tokens: u64 },
}

/// [`TokenTrigger::BelowWindow`] 的预留量（pi: 默认的 `reserveTokens`）。
pub const DEFAULT_RESERVE_TOKENS: u64 = 16_384;

/// [`Config::max_summary_tokens`] 的默认值。先推理再回答的模型把推理算作输出，
/// 摘要要在推理之后放得下：用 2048 个 token 时，deepseek-flash 等推理模型在摘要结束前就用完了。
pub const DEFAULT_MAX_SUMMARY_TOKENS: u32 = 8192;

impl Default for Config {
    fn default() -> Self {
        Self {
            trigger_bytes: None,
            trigger_tokens: None,
            keep_recent_bytes: 64 * 1024,
            max_summary_tokens: DEFAULT_MAX_SUMMARY_TOKENS,
            timeout: Duration::from_secs(120),
        }
    }
}

impl Config {
    /// 对 `model` 的请求是否开启了自动摘要：设置了字节触发，
    /// 或有适用于该模型的 token 触发（[`Config::trigger_tokens_for`]）。
    pub(crate) fn automatic(&self, models: &HashMap<String, ModelMeta>, model: &str) -> bool {
        self.trigger_bytes.is_some() || self.trigger_tokens_for(models, model).is_some()
    }

    /// 对 `model` 的请求的上下文估算 token 数超过这个值时运行自动摘要；
    /// 没有适用于该模型的 token 触发时为 `None`。`models` 给出 [`TokenTrigger::BelowWindow`]
    /// 触发条件据以计算的窗口。
    pub(crate) fn trigger_tokens_for(&self, models: &HashMap<String, ModelMeta>, model: &str) -> Option<u64> {
        match self.trigger_tokens? {
            TokenTrigger::Above(tokens) => Some(tokens),
            TokenTrigger::BelowWindow { reserve_tokens } => models
                .get(model)?
                .context_window?
                .checked_sub(reserve_tokens)
                .filter(|&trigger| Self::leaves_room(trigger, self.keep_recent_bytes)),
        }
    }

    /// token 触发点是否高于摘要保留的近期消息，`trigger_bytes` 也必须如此：
    /// 否则摘要永远无法让上下文降到它以下。
    fn leaves_room(trigger_tokens: u64, keep_recent_bytes: usize) -> bool {
        // 超出 `usize` 的 token 数所占的字节比任何预算都多。
        usize::try_from(trigger_tokens).map_or(true, |tokens| {
            tokens.saturating_mul(BYTES_PER_TOKEN) > keep_recent_bytes
        })
    }

    /// 拒绝无法推进或无法限制外部等待的预算。
    pub fn validate(&self) -> Result<(), InvalidConfig> {
        if self.keep_recent_bytes == 0 {
            return Err(InvalidConfig::ZeroKeepRecentBytes);
        }
        if let Some(TokenTrigger::Above(tokens)) = self.trigger_tokens {
            if tokens == 0 {
                return Err(InvalidConfig::ZeroTriggerTokens);
            }
            if !Self::leaves_room(tokens, self.keep_recent_bytes) {
                return Err(InvalidConfig::TriggerTokensWithinKept);
            }
        }
        if let Some(bytes) = self.trigger_bytes {
            if bytes <= self.keep_recent_bytes {
                return Err(InvalidConfig::TriggerBytesWithinKept);
            }
            // 摘要读取的大约是保留的近期消息之前的内容。
            if bytes - self.keep_recent_bytes > MAX_SOURCE_BYTES {
                return Err(InvalidConfig::TriggerBytesBeyondSource);
            }
        }
        if !(1..=MAX_SUMMARY_TOKENS).contains(&self.max_summary_tokens) {
            return Err(InvalidConfig::MaxSummaryTokens);
        }
        if self.timeout.is_zero() {
            return Err(InvalidConfig::ZeroTimeout);
        }
        Ok(())
    }
}

/// 摘要 [`Config`] 中无法生效的设置。`Display` 按结构体中的字段名称呼它；
/// 从自己的文件读取设置的宿主，按变体对应到自己的键名。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidConfig {
    /// `keep_recent_bytes` 为零。
    #[error("keep_recent_bytes must be greater than zero")]
    ZeroKeepRecentBytes,
    /// `trigger_tokens` 为 `Above(0)`。
    #[error("trigger_tokens must be greater than zero (`None` disables the token trigger)")]
    ZeroTriggerTokens,
    /// `trigger_tokens` 落在摘要保留的近期消息之内，所以摘要永远无法让上下文降到它以下。
    #[error(
        "trigger_tokens must exceed keep_recent_bytes / {per_token}, the tokens the kept recent messages take",
        per_token = BYTES_PER_TOKEN
    )]
    TriggerTokensWithinKept,
    /// `trigger_bytes` 不大于 `keep_recent_bytes`。
    #[error("trigger_bytes must exceed keep_recent_bytes (`None` disables the byte trigger)")]
    TriggerBytesWithinKept,
    /// `trigger_bytes` 比 `keep_recent_bytes` 多出的部分超过 [`MAX_SOURCE_BYTES`]，
    /// 即摘要最多读取的量。
    #[error("trigger_bytes may exceed keep_recent_bytes by at most {max} bytes, the most a summary reads", max = MAX_SOURCE_BYTES)]
    TriggerBytesBeyondSource,
    /// `max_summary_tokens` 为零或超过 [`MAX_SUMMARY_TOKENS`]。
    #[error("max_summary_tokens must be 1..={max}", max = MAX_SUMMARY_TOKENS)]
    MaxSummaryTokens,
    /// `timeout` 为零。
    #[error("summary timeout must be greater than zero")]
    ZeroTimeout,
}

/// 代替内核自己向模型的请求，为一次摘要做出摘要。
/// agent 在 [`AgentConfig::summarizer`](crate::AgentConfig::summarizer) 中接受一个；
/// 没有时内核请求模型，这个请求可以从会话中重建。
///
/// 无论哪种方式都由内核掌控：摘要何时运行、读取什么（最多 [`MAX_SOURCE_BYTES`]）、
/// 开始与结果或失败的记录、每条事实都引用边界之前的记录的检查，以及时间与取消的界限。使用摘要器时，
/// 开始记录写下它的名字而不是请求：摘要是怎样做出的不在会话里。
#[async_trait]
pub trait Summarizer: Send + Sync {
    /// 在它服务的每次摘要的开始记录中写明摘要器的名字。不能为空白。
    fn name(&self) -> &str;

    /// `source` 的摘要。每条事实至少引用边界之前一条记录的 `entry_id`：`source` 中的记录，
    /// 或 `source` 中上一份摘要引用的记录，但不能是那份摘要本身；
    /// 一份摘要最多 [`MAX_SUMMARY_BYTES`]，每类陈述最多 [`MAX_SUMMARY_STATEMENTS`] 条，
    /// 并且必须让上下文变小。错误说明摘要为什么失败，由失败记录保存。
    /// 内核最多等待 [`Config::timeout`]，运行被取消时停止等待；panic 会让摘要失败。
    ///
    /// [`MAX_SUMMARY_BYTES`]: crate::transcript::MAX_SUMMARY_BYTES
    /// [`MAX_SUMMARY_STATEMENTS`]: crate::transcript::MAX_SUMMARY_STATEMENTS
    async fn summarize(&self, source: &SummarySource<'_>) -> Result<Summarized, String>;
}

/// 摘要器读取的内容。字段只会增加，所以这个结构体是 `#[non_exhaustive]`。
#[derive(Debug)]
#[non_exhaustive]
pub struct SummarySource<'a> {
    /// 边界之前的上下文，最早的在前，按模型可能看到的样子：生效中的上一份摘要代替它所替换的记录，
    /// 工具结果不带细节与用量。
    pub records: &'a [ProjectedMessage],
    /// 摘要可以占用的输出 token 数（[`Config::max_summary_tokens`]），供请求模型的摘要器使用。
    pub max_summary_tokens: u32,
    /// 运行被取消时，以及内核不再等待摘要时取消。
    pub cancel: CancelSignal,
}

/// 摘要器做出的内容。
#[derive(Clone, Debug, PartialEq)]
pub struct Summarized {
    pub summary: CompactionSummary,
    /// 做出摘要的用量。它计入运行的用量，所以算进 token 与费用预算；不请求模型的摘要器为零。
    pub usage: Usage,
}

/// 一次摘要怎样结束，与它的 [`Report`] 所说的一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// 摘要已记录，代替它边界之前的记录。
    Completed,
    /// 没有足够旧的内容可以摘要。
    Noop,
    /// 摘要失败，上下文保持原样；`error` 说明原因。
    Failed,
    /// 摘要被取消，上下文保持原样。
    Cancelled,
}

/// 一次摘要的花费与结束方式，包括失败的请求。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub outcome: Outcome,
    /// 请求的摘要数：0 或 1。不论是内核请求了模型，还是宿主的摘要器做出了摘要，
    /// 每次都算作运行的一次模型请求。
    pub requests: u32,
    /// 做出摘要的用量；没有做出时为零。
    pub usage: Usage,
    /// 摘要之前的上下文大小。
    pub input_bytes: usize,
    /// 摘要之后的上下文大小；摘要没有完成时等于 `input_bytes`。
    pub output_bytes: usize,
    /// 完成的摘要的 `compaction` 记录。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    /// 没有完成的摘要为什么以这种方式结束。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<Compacted> for Report {
    fn from(compacted: Compacted) -> Self {
        let Compacted {
            reply,
            usage,
            input_bytes,
            end,
        } = compacted;
        let requests = reply.requests();
        let (outcome, output_bytes, entry_id, error) = match end {
            End::Noop => (Outcome::Noop, input_bytes, None, None),
            End::Completed { entry_id, output_bytes } => (Outcome::Completed, output_bytes, Some(entry_id), None),
            End::Failed(error) => (Outcome::Failed, input_bytes, None, Some(error)),
            End::Cancelled(error) => (Outcome::Cancelled, input_bytes, None, Some(error)),
            End::Unrecorded(error) => (Outcome::Failed, input_bytes, None, Some(format!("{error:#}"))),
        };
        Self {
            outcome,
            requests,
            usage,
            input_bytes,
            output_bytes,
            entry_id,
            error,
        }
    }
}

/// 一次摘要的花费与结束方式，供内核使用；[`Report`] 是给前端的同一内容。
pub(crate) struct Compacted {
    /// 摘要请求拿回了什么。
    pub(crate) reply: SummaryReply,
    /// 做出摘要的用量；没有做出时为零。
    pub(crate) usage: Usage,
    /// 摘要之前的上下文大小。
    pub(crate) input_bytes: usize,
    pub(crate) end: End,
}

impl Compacted {
    /// 在发出请求之前就结束的摘要。
    pub(crate) fn without_request(input_bytes: usize, end: End) -> Self {
        Self {
            reply: SummaryReply::NotRequested,
            usage: Usage::default(),
            input_bytes,
            end,
        }
    }
}

/// 一次摘要的摘要请求拿回了什么。只有请求得到了回答时，失败后再请求才会再付一次费用：
/// 没得到回答的请求下次可能成功。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SummaryReply {
    /// 没有发出请求。
    NotRequested,
    /// 没有完整的回答：provider 失败、流断开，或超时。
    Missing,
    /// 模型或宿主的摘要器作出了回答。
    Answered,
}

impl SummaryReply {
    /// 它计入的模型请求数：0 或 1。
    pub(crate) fn requests(self) -> u32 {
        match self {
            Self::NotRequested => 0,
            Self::Missing | Self::Answered => 1,
        }
    }
}

/// 一次摘要怎样结束。
pub(crate) enum End {
    /// 在保留 system 消息与最新输入的前提下，没有足够旧的内容可以摘要。
    Noop,
    /// 摘要已记录：会话的投影就是新的上下文。
    Completed {
        /// `compaction` 记录。
        entry_id: String,
        /// 放入摘要后的上下文大小。
        output_bytes: usize,
    },
    /// 摘要因为这个原因失败，上下文保持原样。
    Failed(String),
    /// 运行在摘要完成之前被取消：文本是 `compaction cancelled`，或随取消一起出现的失败。
    Cancelled(String),
    /// 会话无法记录摘要的某一步，所以运行必须停止：它接下来做的事同样无法记录。
    Unrecorded(anyhow::Error),
}

/// 摘要由谁发起。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Initiative {
    /// 有人请求了它。
    Manual,
    /// 由运行发起：上下文在请求之前越过了触发条件，或者模型以超出上下文为由拒绝了请求。
    /// 此时结果必须低于每个已设置的触发条件，这样下一次请求不会再次越过，事件中标为 `automatic`。
    Automatic,
}

/// `messages` 按模型可能看到的样子（不带工具结果的细节）序列化后的字节数，
/// 每张图片按 [`IMAGE_BYTES`] 计而不按其数据计；不是 tokenizer，也不保证符合模型的上下文窗口。
pub fn context_bytes(messages: &[Message]) -> Result<usize> {
    let text = serialized_bytes(&as_text(messages))?;
    Ok(text.saturating_add(image_count(messages).saturating_mul(IMAGE_BYTES)))
}

/// 估算时一张图片折算成的序列化上下文字节数（pi: `ESTIMATED_IMAGE_CHARS`）：
/// 图片数据几乎说明不了它占多少 token，API 按像素尺寸计算。
pub const IMAGE_BYTES: usize = 4800;

/// `value` 序列化后有多少字节，计数时不保留这些字节。
fn serialized_bytes(value: &impl serde::Serialize) -> Result<usize> {
    struct Count(usize);

    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

/// 估算时算作一个 token 的序列化上下文字节数（pi: `estimateTokens`，`Math.ceil(chars / 4)`）。
pub const BYTES_PER_TOKEN: usize = 4;

/// 对下一次请求的上下文所含 token 数的估算（pi: `estimateProjectedContextTokens`）：
/// 最后一个用量仍能测量上下文的回答所计的提示与输出 token，加上它之后消息的字节估算；
/// 没有这样的回答时，用全部字节估算。只是估算：用量计的是请求发送时的样子，字节也不等于 token。
pub fn context_tokens(transcript: &Transcript) -> Result<u64> {
    let (measured, rest) = transcript.measured_context();
    let known = measured.map_or(0, |usage| usage.input_and_output());
    Ok(known.saturating_add(estimated_tokens(context_bytes(&rest)?)))
}

/// 没有回答能测量时（例如刚做完摘要，[`context_tokens`]），
/// `bytes` 字节的序列化上下文估算含有的 token 数。
pub(crate) fn estimated_tokens(bytes: usize) -> u64 {
    // 在 Rust 支持的所有目标平台上，`usize` 都能放进 `u64`；否则计数取饱和值。
    u64::try_from(bytes.div_ceil(BYTES_PER_TOKEN)).unwrap_or(u64::MAX)
}

/// 一条消息按模型可能看到的样子的字节数，图片按 [`context_bytes`] 的方式计。
fn message_bytes(message: &Message) -> Result<usize> {
    let alone = std::slice::from_ref(message);
    let text = serialized_bytes(&as_text(alone)[0])?;
    Ok(text.saturating_add(image_count(alone).saturating_mul(IMAGE_BYTES)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 已知的模型 `id` 信息：上下文窗口为 `tokens`，没有价格。
    fn window(id: &str, tokens: u64) -> HashMap<String, ModelMeta> {
        let meta = ModelMeta {
            context_window: Some(tokens),
            cost: None,
            takes_images: false,
        };
        HashMap::from([(id.to_string(), meta)])
    }

    /// token 触发点低于模型窗口 `reserve_tokens` 的设置。
    fn below_window(reserve_tokens: u64) -> Config {
        Config {
            trigger_tokens: Some(TokenTrigger::BelowWindow { reserve_tokens }),
            ..Config::default()
        }
    }

    #[test]
    fn an_image_counts_as_an_estimate_not_by_its_data() {
        use crate::ai::Image;

        let image = |bytes: usize| Image {
            mime_type: "image/png".into(),
            data: "A".repeat(bytes),
        };
        let small = Message::user_with_images("look", vec![image(8)]);
        let large = Message::user_with_images("look", vec![image(1_000_000)]);
        let small = std::slice::from_ref(&small);

        assert_eq!(context_bytes(small).unwrap(), context_bytes(&[large]).unwrap());
        let without = context_bytes(&[Message::user("look")]).unwrap();
        let with = context_bytes(small).unwrap();
        assert!(
            with > without + IMAGE_BYTES - 64 && with <= without + IMAGE_BYTES + 64,
            "{without} {with}"
        );
        assert_eq!(
            message_bytes(&small[0]).unwrap(),
            with - 2,
            "the same count, without the array's brackets"
        );
    }

    #[test]
    fn a_token_trigger_below_the_window_follows_the_window_of_the_model_asked() {
        let config = below_window(DEFAULT_RESERVE_TOKENS);
        let mut models = window("m", 100_000);
        models.extend(window("small", 50_000));

        assert_eq!(
            config.trigger_tokens_for(&models, "m"),
            Some(100_000 - DEFAULT_RESERVE_TOKENS)
        );
        assert_eq!(
            config.trigger_tokens_for(&models, "small"),
            Some(50_000 - DEFAULT_RESERVE_TOKENS)
        );
        assert_eq!(
            config.trigger_tokens_for(&models, "unknown"),
            None,
            "no window, no trigger"
        );
    }

    #[test]
    fn a_token_trigger_of_a_number_of_tokens_is_kept_whatever_the_window() {
        let config = Config {
            trigger_tokens: Some(TokenTrigger::Above(100_000 - DEFAULT_RESERVE_TOKENS)),
            ..Config::default()
        };

        assert_eq!(
            config.trigger_tokens_for(&window("m", 50_000), "m"),
            Some(100_000 - DEFAULT_RESERVE_TOKENS),
            "an explicit value stays"
        );
    }

    #[test]
    fn a_window_within_the_reserve_or_the_kept_messages_gives_no_token_trigger() {
        let small = below_window(1000);
        assert_eq!(
            small.trigger_tokens_for(&window("m", 1000), "m"),
            None,
            "a window within the reserve sets nothing"
        );
        assert!(
            !small.automatic(&window("m", 1000), "m"),
            "nothing turns automatic compaction on when the window is within the reserve"
        );
        // 20000 个 token 减去默认预留量，会落在摘要默认保留的近期消息之内。
        assert_eq!(
            below_window(DEFAULT_RESERVE_TOKENS).trigger_tokens_for(&window("m", 20_000), "m"),
            None,
            "no trigger a summary could never bring the context under"
        );
    }

    #[test]
    fn a_token_trigger_must_lie_above_zero_and_the_kept_messages() {
        assert!(
            Config {
                trigger_tokens: Some(TokenTrigger::Above(100)),
                ..Config::default()
            }
            .validate()
            .unwrap_err()
            .to_string()
            .contains("keep_recent_bytes")
        );
        assert!(
            Config {
                trigger_tokens: Some(TokenTrigger::Above(0)),
                ..Config::default()
            }
            .validate()
            .is_err()
        );
        assert!(Config::default().validate().is_ok());
        assert!(!Config::default().automatic(&HashMap::new(), "m"));
    }
}
