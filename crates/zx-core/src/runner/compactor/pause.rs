//! 付费的自动摘要失败之后的暂停。

use super::{Compacted, End, SummaryReply};
use crate::compaction;
use crate::runner::RunnerConfig;
use crate::transcript::Transcript;

/// 请求之前的自动摘要为什么暂停：一次付费的摘要请求失败了，每次提示都重复它，
/// 就会为同样的失败一再付费。上下文再增长一段之后（[`compaction::Config::retry_tokens_for`]），
/// 它会再试一次。一次成功的摘要（包括手动摘要）或换模型会恢复它；
/// 从被模型以过长为由拒绝的上下文中恢复时不等它（`after_failure`）。运行器持有它，
/// 所以暂停比一次提示活得久，也比 future 被丢弃的运行活得久。暂停期间，
/// 它保存自动摘要改为等待的触发点（估算的 token 数），以代替原本的触发点。
#[derive(Default)]
pub(crate) struct CompactionPause(Option<u64>);

impl CompactionPause {
    /// 暂停期间自动摘要等待的触发点。
    pub(crate) fn resume_above(&self) -> Option<u64> {
        self.0
    }

    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }

    /// 在摘要请求得到了回答的失败之后暂停（再问一次就要再付一次费），等到 `transcript` 现在的上下文
    /// 再增长一段；成功之后恢复。其他结束方式不改变什么：没得到回答的请求下次可能成功。
    pub(super) fn note(&mut self, compacted: &Compacted, transcript: &Transcript, config: &RunnerConfig) {
        let answered = compacted.reply == SummaryReply::Answered;
        match &compacted.end {
            End::Completed { .. } => self.clear(),
            End::Failed(_) | End::Unrecorded(_) if answered => self.0 = retry_above(transcript, config),
            End::Failed(_) | End::Unrecorded(_) | End::Noop | End::Cancelled(_) => {}
        }
    }
}

/// 暂停的自动摘要等待的触发点，按 `transcript` 现在的上下文与 `config` 所请求的模型计算。
fn retry_above(transcript: &Transcript, config: &RunnerConfig) -> Option<u64> {
    // 度量失败不会启动摘要：它无法度量的上下文，
    // 会让下一次自动摘要的运行在检查触发点之前就停止（`prepare_context`）。
    let now = compaction::context_tokens(transcript).ok()?;
    config.compaction.retry_tokens_for(&config.models, &config.model, now)
}
