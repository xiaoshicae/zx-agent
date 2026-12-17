//! 聊天里的审批：一张带按钮的卡片，由审批人的点击决定。
//!
//! 读取运行的任务把运行的审批事件转交给 worker（[`RunEvents`](super::progress::RunEvents)）：worker
//! 为每个请求发一张卡片，审批人点击时解决该请求，运行报告审批如何结束时关闭卡片。

use serde_json::Value;
use zx_agent::events::{ApprovalResult, Event, EventKind};
use zx_util::text::clip;

use crate::{ApprovalCard, ApprovalId};

/// 卡片上显示的命令或参数文本的最大长度；更长的以 "..." 结尾。卡片是用来一眼做出决定的；
/// 完整的调用在会话文件里。
const MAX_SUMMARY_CHARS: usize = 1500;

/// worker 依次得知的审批情况：某个调用在等审批，然后运行报告它如何结束。两者走同一个通道，
/// 所以请求总是在其结果到达之前就已知。
pub(super) enum ApprovalUpdate {
    /// 某个调用在等审批：worker 发出它的卡片。
    Requested {
        /// 请求在运行中的 ID，也是卡片的 ID。
        id: ApprovalId,
        card: ApprovalCard,
    },
    Resolved {
        /// 结束的请求；会话授权覆盖了该调用、没有询问任何人时为 `None`。
        id: Option<ApprovalId>,
        tool_call_id: String,
        tool: String,
        result: ApprovalResult,
        /// 运行报告它的时刻，自 Unix 纪元以来的毫秒数：即审批结束的时刻，早于卡片关闭。
        ended_ms: u64,
    },
}

/// `event` 告诉 worker 的审批情况；与审批无关时为 `None`。
pub(super) fn approval_update(event: &Event) -> Option<ApprovalUpdate> {
    match &event.event {
        EventKind::ApprovalRequested {
            approval_id,
            tool_name,
            args,
            reason,
            ..
        } => Some(ApprovalUpdate::Requested {
            id: ApprovalId(approval_id.clone()),
            card: ApprovalCard {
                tool: tool_name.clone(),
                summary: summarize(args),
                reason: reason.clone(),
            },
        }),
        EventKind::ApprovalResolved {
            approval_id,
            tool_call_id,
            tool_name,
            approval,
            ..
        } => Some(ApprovalUpdate::Resolved {
            id: approval_id.clone().map(ApprovalId),
            tool_call_id: tool_call_id.clone(),
            tool: tool_name.clone(),
            result: *approval,
            ended_ms: event.at_ms,
        }),
        // 与审批无关：以后新增的审批事件要在上面单独区分。
        EventKind::RunStart { .. }
        | EventKind::RunEnd { .. }
        | EventKind::AttemptStart { .. }
        | EventKind::StepStart { .. }
        | EventKind::RequestStart { .. }
        | EventKind::MessageStart { .. }
        | EventKind::MessageUpdate { .. }
        | EventKind::MessageEnd { .. }
        | EventKind::CustomEntry { .. }
        | EventKind::ToolExecutionStart { .. }
        | EventKind::ToolExecutionUpdate { .. }
        | EventKind::ToolDecision { .. }
        | EventKind::ToolExecutionEnd { .. }
        | EventKind::StepEnd { .. }
        | EventKind::AttemptEnd { .. }
        | EventKind::RetryScheduled { .. }
        | EventKind::ContextOverflow { .. }
        | EventKind::ContextEdited { .. }
        | EventKind::HookFailed { .. }
        | EventKind::CompactionStart { .. }
        | EventKind::CompactionEnd { .. }
        | EventKind::CompactionFailed { .. }
        | EventKind::ToolCallRecovered { .. } => None,
    }
}

/// bash 调用的命令，或其他调用的参数，最多 [`MAX_SUMMARY_CHARS`] 个字符。
fn summarize(arguments: &Value) -> String {
    // `command` 是 bash 工具（`zx_agent::builtin`）的参数，它没有用常量给出这个名字：
    // 这是这里唯一与某个工具耦合的地方，为的是让 shell 命令在卡片上读起来像命令。
    match arguments.get("command").and_then(Value::as_str) {
        Some(command) => clip(command, MAX_SUMMARY_CHARS),
        None => clip(&arguments.to_string(), MAX_SUMMARY_CHARS),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_card_shows_the_command_of_a_shell_call() {
        assert_eq!(summarize(&json!({"command": "kubectl get pods"})), "kubectl get pods");
    }

    #[test]
    fn a_card_shows_the_arguments_of_other_calls() {
        assert_eq!(summarize(&json!({"path": "a.txt"})), r#"{"path":"a.txt"}"#);
    }

    #[test]
    fn a_long_command_is_cut_at_a_character_boundary() {
        let command = "界".repeat(MAX_SUMMARY_CHARS + 5);
        let summary = summarize(&json!({ "command": command }));
        assert_eq!(summary.chars().count(), MAX_SUMMARY_CHARS + "...".len());
        assert!(summary.ends_with("界..."));
    }

    #[test]
    fn a_command_of_exactly_the_limit_is_kept_whole() {
        let command = "a".repeat(MAX_SUMMARY_CHARS);
        assert_eq!(summarize(&json!({ "command": command.clone() })), command);
    }
}
