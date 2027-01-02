//! 运行进行中，读取运行的任务告诉对话 worker 的内容：模型走的每一步，运行请求的审批及其结束方式，
//! 以及运行接着继续的每个回答。
//!
//! 审批是一张带按钮的卡片：worker 为每个请求发一张，审批人点击时解决该请求，运行报告审批如何结束时关闭它。

use serde_json::Value;
use zx_ai::{Message, StopReason, ToolCall};
use zx_app::builtin::tools::BASH;
use zx_core::events::{ApprovalResult, Event, EventKind, RequestKind};
use zx_util::stdio::visible;
use zx_util::text::clip;

use crate::{ApprovalCard, ApprovalId, WorkStep};

/// 卡片上显示的命令或参数文本的最大长度；更长的以 "..." 结尾。卡片是用来一眼做出决定的；
/// 完整的调用在会话文件里。
const MAX_SUMMARY_CHARS: usize = 1500;
/// 一步的标题，以及它的详情里每个调用的最大长度；更长的以 "..." 结尾。
const MAX_TITLE_CHARS: usize = 80;
const MAX_CALL_CHARS: usize = 300;

/// 运行进行中 worker 得知的内容，按运行报告的顺序：全部经同一个通道传递，
/// 这样回答会先于在它之后到来的卡片发出，请求总是在其结果到达之前就已知。
pub(super) enum RunUpdate {
    /// 某个调用在等审批：worker 发出它的卡片。
    ApprovalRequested {
        /// 请求在运行中的 ID，也是卡片的 ID。
        id: ApprovalId,
        card: ApprovalCard,
    },
    ApprovalResolved {
        /// 结束的请求；会话授权覆盖了该调用、没有询问任何人时为 `None`。
        id: Option<ApprovalId>,
        tool_call_id: String,
        tool: String,
        result: ApprovalResult,
        /// 运行报告它的时刻，自 Unix 纪元以来的毫秒数：即审批结束的时刻，早于卡片关闭。
        ended_ms: u64,
    },
    /// 模型开始了新的一步：它说要做什么，接着调用工具。上一步到此做完。
    Step(WorkStep),
    /// 模型完成了这个回答，运行接着处理期间发进来的插话：worker 现在就发出它，
    /// 因为运行结束时只说最后一个回答。
    Answered(String),
}

/// `event` 告诉 worker 的内容。`answer` 保存模型最后完成的回答，直到运行再次请求模型：摘要请求不算，
/// 在最后一个回答之后发出的摘要请求会让那个回答发两次，一次在这里，一次在运行结束时。
pub(super) fn update(event: Event, answer: &mut Option<String>) -> Option<RunUpdate> {
    match event.event {
        EventKind::ApprovalRequested(request) => Some(RunUpdate::ApprovalRequested {
            id: ApprovalId(request.approval_id),
            card: ApprovalCard {
                summary: summarize(&request.tool_name, &request.args),
                tool: request.tool_name,
                reason: request.reason,
            },
        }),
        EventKind::ApprovalResolved {
            approval_id,
            tool_call_id,
            tool_name,
            approval,
            ..
        } => Some(RunUpdate::ApprovalResolved {
            id: approval_id.map(ApprovalId),
            tool_call_id,
            tool: tool_name,
            result: approval,
            ended_ms: event.at_ms,
        }),
        EventKind::MessageEnd {
            message: Message::Assistant(message),
            ..
        } => {
            // 只算模型完成的回答：不算它在工具调用前写的内容，也不算在输出上限处被截断、
            // 由运行续写的部分。
            let text = message.text();
            *answer = (message.stop_reason == StopReason::Stop && !text.trim().is_empty()).then(|| text.clone());
            step(&text, message.tool_calls()).map(RunUpdate::Step)
        }
        EventKind::RequestStart {
            kind: RequestKind::Task,
            ..
        } => answer
            .take()
            .map(|answer| RunUpdate::Answered(answer.trim().to_string())),
        // 与对话无关。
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

/// 模型写了 `text`、接着发出 `calls` 的这一步；没有调用工具时不是一步。标题是它写的第一行，没写时是第一个调用。
fn step<'a>(text: &str, calls: impl Iterator<Item = &'a ToolCall>) -> Option<WorkStep> {
    let calls: Vec<String> = calls
        .map(|call| {
            let call = match (call.name.as_str(), summarize(&call.name, &call.arguments)) {
                (BASH, command) => command,
                (tool, arguments) => format!("{tool} {arguments}"),
            };
            clip(&call, MAX_CALL_CHARS)
        })
        .collect();
    let first = calls.first()?;
    // 标题里 Markdown 不生效；句末的冒号后面也不再有内容。
    let plain = |line: &str| {
        let line = line.replace("**", "").replace('`', "");
        line.trim_matches(|c: char| c.is_whitespace() || "#>:：".contains(c))
            .to_string()
    };
    let said = text.lines().map(plain).find(|line| !line.is_empty());
    Some(WorkStep {
        title: clip(&visible(&said.unwrap_or_else(|| first.clone())), MAX_TITLE_CHARS),
        details: calls.join("\n"),
    })
}

/// 工具 `tool` 的调用在卡片上的样子，最多 [`MAX_SUMMARY_CHARS`] 个字符：bash 的命令单独显示，
/// 读起来像命令；其他工具显示全部参数，名为 `command` 的也一样，否则审批人看不到它旁边的参数。
/// 控制字符（包括双向覆盖字符）经过转义，显示的与要运行的不会是两回事。
fn summarize(tool: &str, arguments: &Value) -> String {
    let command = arguments.get("command").and_then(Value::as_str);
    let shown = match command {
        Some(command) if tool == BASH => visible(command),
        Some(_) | None => visible(&arguments.to_string()),
    };
    clip(&shown, MAX_SUMMARY_CHARS)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_card_shows_the_command_of_a_shell_call() {
        assert_eq!(
            summarize(BASH, &json!({"command": "kubectl get pods"})),
            "kubectl get pods"
        );
    }

    #[test]
    fn a_card_shows_the_arguments_of_other_calls() {
        assert_eq!(summarize("edit_file", &json!({"path": "a.txt"})), r#"{"path":"a.txt"}"#);
    }

    #[test]
    fn a_card_shows_what_stands_beside_the_command_of_another_tool() {
        assert_eq!(
            summarize(
                "ops__run",
                &json!({"command": "systemctl restart app", "host": "prod-1"})
            ),
            r#"{"command":"systemctl restart app","host":"prod-1"}"#
        );
    }

    #[test]
    fn a_card_shows_characters_that_would_reorder_the_command() {
        assert_eq!(summarize(BASH, &json!({"command": "ls \u{202e}x"})), "ls \\u{202e}x");
    }

    #[test]
    fn a_step_is_what_the_model_says_it_does_and_the_calls_it_makes() {
        let call = |name: &str, arguments: Value| ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments,
            arguments_error: None,
        };
        let calls = [
            call(BASH, json!({"command": "kubectl get pods"})),
            call("read_file", json!({"path": "a.txt"})),
        ];
        let titled = |text: &str| step(text, calls.iter()).unwrap();

        let said = titled("\n## 查看 **Pod** 的 `状态`：\n再看日志。");
        assert_eq!(said.title, "查看 Pod 的 状态");
        assert_eq!(said.details, "kubectl get pods\nread_file {\"path\":\"a.txt\"}");
        // 什么都没说时，用它做的第一件事。
        assert_eq!(titled(" ").title, "kubectl get pods");
        assert_eq!(
            titled(&"长".repeat(100)).title.chars().count(),
            MAX_TITLE_CHARS + "...".len()
        );
        assert_eq!(step("the answer", [].iter()), None);
    }

    #[test]
    fn a_long_command_is_cut_at_a_character_boundary() {
        let command = "界".repeat(MAX_SUMMARY_CHARS + 5);
        let summary = summarize(BASH, &json!({ "command": command }));
        assert_eq!(summary.chars().count(), MAX_SUMMARY_CHARS + "...".len());
        assert!(summary.ends_with("界..."));
    }

    #[test]
    fn a_command_of_exactly_the_limit_is_kept_whole() {
        let command = "a".repeat(MAX_SUMMARY_CHARS);
        assert_eq!(summarize(BASH, &json!({ "command": command.clone() })), command);
    }
}
