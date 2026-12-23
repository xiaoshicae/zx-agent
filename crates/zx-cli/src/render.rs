//! 供终端、日志或客户端使用的关于调用、事件与会话的文字，由 run、chat、acp 与会话列表共用。名字、
//! 参数与错误来自模型、工具与服务器，所以这里输出的任何内容都不能操控终端。

use serde_json::Value;
use zx_ai::{AssistantMessage, Message, StopReason};
use zx_app::builtin::tools::{EDIT_FILE, PATCH_DETAIL, WRITE_FILE};
use zx_core::events::{EventKind, Interruption};
use zx_util::text::clip;

/// 审批中内联显示的参数字符串的字符数；更长或多行的字符串改为缩进的块。
const INLINE_CHARS: usize = 80;
/// 审批中一个参数字符串显示的行数。其余的行会计数，让用户在批准前知道哪些没显示。
const BLOCK_LINES: usize = 60;
/// 说明调用做什么的参数字段，代替整个 JSON 显示：第一个出现的是调用的主要值，其余以 `name=value`
/// 跟在后面。
const LABEL_FIELDS: [&str; 3] = ["command", "pattern", "path"];
/// 进度行或结果行上、或作为客户端标题时，调用标签的字符数；审批则全部显示。
const LABEL_CHARS: usize = 80;
/// 列表中或作为客户端标题时，会话名字或第一个提示词显示的字符数。
const PROMPT_PREVIEW_CHARS: usize = 60;
/// 在列表或启动横幅中给人看的时间显示方式：精确到分钟。
const LOCAL_TIME_FORMAT: &str = "%Y-%m-%d %H:%M";

/// 截短到 [`LABEL_CHARS`] 的 [`describe_call`]，用于列出调用的行。
pub(crate) fn call_label(name: &str, args: &Value) -> String {
    clip(&describe_call(name, args), LABEL_CHARS)
}

/// `name: <main argument> other=value`，或 `name: <arguments as JSON>`；不截短，控制字符被转义，
/// 多行命令保持在一行内，由 [`describe_arguments`] 再逐行列出。
pub(crate) fn describe_call(name: &str, args: &Value) -> String {
    let mut labels = label_fields(args);
    let detail = match labels.next() {
        Some((_, main)) => {
            let mut detail = main.to_string();
            for (field, value) in labels {
                detail.push_str(&format!(" {field}={value}"));
            }
            detail
        }
        None => args.to_string(),
    };
    format!("{}: {}", visible(name), visible(&detail).replace('\n', " "))
}

/// `args` 中以字符串形式给出的标签字段，按 [`LABEL_FIELDS`] 的顺序排列。
fn label_fields(args: &Value) -> impl Iterator<Item = (&'static str, &str)> {
    LABEL_FIELDS.iter().filter_map(move |field| {
        args.as_object()
            .and_then(|fields| fields.get(*field))
            .and_then(Value::as_str)
            .map(|value| (*field, value))
    })
}

/// [`describe_call`] 省略或压成一行的参数，以易读的形式给出：标量内联显示，
/// 长字符串或多行字符串显示为带行数的缩进块，数组与对象按路径显示。不做 JSON 转义，
/// 所以要写入的文件看起来就是文件本身。
pub(crate) fn describe_arguments(args: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    match args.as_object() {
        Some(fields) => {
            let shown: Vec<&str> = label_fields(args)
                .filter(|(_, value)| !value.contains('\n'))
                .map(|(field, _)| field)
                .collect();
            for (key, value) in fields {
                if !shown.contains(&key.as_str()) {
                    describe_value(&visible(key), value, &mut lines);
                }
            }
        }
        None => describe_value("arguments", args, &mut lines),
    }
    lines
}

/// `value` 的各行，追加到 `lines`；`path` 指明它在参数中的位置，控制字符已经转义。
fn describe_value(path: &str, value: &Value, lines: &mut Vec<String>) {
    match value {
        Value::String(text) if text.contains('\n') || text.chars().count() > INLINE_CHARS => {
            let total = text.lines().count();
            lines.push(format!("{path} ({total} line(s)):"));
            for line in text.lines().take(BLOCK_LINES) {
                lines.push(format!("    {}", visible(line)));
            }
            if total > BLOCK_LINES {
                lines.push(format!("    … {} more line(s) not shown", total - BLOCK_LINES));
            }
        }
        Value::String(text) => lines.push(format!("{path}: {}", visible(text))),
        Value::Array(items) if items.is_empty() => lines.push(format!("{path}: []")),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                describe_value(&format!("{path}[{index}]"), item, lines);
            }
        }
        Value::Object(fields) if fields.is_empty() => lines.push(format!("{path}: {{}}")),
        Value::Object(fields) => {
            for (key, item) in fields {
                describe_value(&format!("{path}.{}", visible(key)), item, lines);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => lines.push(format!("{path}: {value}")),
    }
}

/// 调用 `tool_name` 的结果详情中的 unified 补丁，在调用是 [`EDIT_FILE`] 的调用、
/// 或是替换了文本文件的 [`WRITE_FILE`] 调用时：它改了什么，代替模型收到的文本显示。
pub(crate) fn patch_of<'a>(tool_name: &str, details: Option<&'a Value>) -> Option<&'a str> {
    if ![EDIT_FILE, WRITE_FILE].contains(&tool_name) {
        return None;
    }
    details?.get(PATCH_DETAIL)?.as_str()
}

/// 一行的严重程度，供给行着色的终端使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Severity {
    /// 进度与事务性信息。
    Info,
    /// 可恢复的问题。
    Warn,
    /// 失败。
    Error,
}

/// 关于异常结束的回答的一行，附其严重程度：它的错误，或它碰到的输出 token 上限。
pub(crate) fn answer_end_line(message: &AssistantMessage) -> Option<(Severity, String)> {
    if let Some(error) = &message.error_message {
        Some((
            Severity::Error,
            format!("[model] {}: {}", message.stop_reason.name(), visible(error)),
        ))
    } else if message.stop_reason == StopReason::Length {
        Some((
            Severity::Warn,
            format!(
                "[model] {}: the response hit the output token limit",
                StopReason::Length.name()
            ),
        ))
    } else {
        None
    }
}

/// 文本输出中 `event` 对应的 stderr 行，附其严重程度，由 `run` 与 chat 共用。名字、
/// 参数与错误来自模型、服务器或钩子，所以要转义。回答的文本由各调用方自己显示，这里只说明它的异常结束。
#[expect(clippy::too_many_lines, reason = "one arm per event variant")]
pub(crate) fn progress_line(event: &EventKind) -> Option<(Severity, String)> {
    let line = match event {
        EventKind::MessageEnd {
            message: Message::Assistant(message),
            ..
        } => return answer_end_line(message),
        EventKind::ToolExecutionStart { tool_name, args, .. } => {
            (Severity::Info, format!("[tool] {}", call_label(tool_name, args)))
        }
        EventKind::ToolExecutionUpdate { tool_name, content, .. } => (
            Severity::Info,
            format!("[tool] {}: {}", visible(tool_name), visible(content)),
        ),
        EventKind::ToolExecutionEnd {
            tool_name,
            is_error,
            duration_ms,
            ..
        } => {
            let status = if *is_error { "error" } else { "ok" };
            let duration = duration_ms.map(|ms| format!(" {ms}ms")).unwrap_or_default();
            (
                Severity::Info,
                format!("[tool] {} -> {status}{duration}", visible(tool_name)),
            )
        }
        // 失败的回答刚刚说明了错误（[`answer_end_line`]）：重试与溢出都不重复它。
        EventKind::RetryScheduled {
            retry,
            max_retries,
            delay_ms,
            ..
        } => (Severity::Warn, format!("[retry] {retry}/{max_retries} in {delay_ms}ms")),
        EventKind::ContextOverflow { .. } => (
            Severity::Warn,
            "[overflow] context too long; compacting before another attempt".to_string(),
        ),
        EventKind::CompactionStart { input_bytes, .. } => (
            Severity::Info,
            format!("[compact] summarizing {input_bytes} context bytes"),
        ),
        EventKind::CompactionEnd {
            input_bytes,
            output_bytes,
            ..
        } => (
            Severity::Info,
            format!("[compact] {input_bytes} -> {output_bytes} context bytes"),
        ),
        EventKind::CompactionFailed { error, .. } => (Severity::Error, format!("[compact] {}", visible(error))),
        EventKind::ToolCallRecovered {
            tool_call_id,
            tool_name,
            state,
        } => (
            Severity::Warn,
            format!(
                "[recover] {} {}: {}",
                visible(tool_name),
                visible(tool_call_id),
                describe_interruption(*state)
            ),
        ),
        // 错误中指明钩子与阶段："<hook> after_tool failed: <reason>"。
        EventKind::HookFailed { error, .. } => (Severity::Error, format!("[hook] {}", visible(error))),
        EventKind::CustomEntry { custom_type, .. } => {
            (Severity::Info, format!("[extension] recorded {}", visible(custom_type)))
        }
        EventKind::RunStart { .. }
        | EventKind::RunEnd { .. }
        | EventKind::AttemptStart { .. }
        | EventKind::StepStart { .. }
        | EventKind::RequestStart { .. }
        | EventKind::MessageStart { .. }
        | EventKind::MessageUpdate { .. }
        | EventKind::MessageEnd { .. }
        | EventKind::ToolDecision { .. }
        | EventKind::ApprovalRequested(_)
        | EventKind::ApprovalResolved { .. }
        | EventKind::StepEnd { .. }
        | EventKind::AttemptEnd { .. }
        | EventKind::ContextEdited { .. } => return None,
    };
    Some(line)
}

/// 被中断的运行留下的、没有结果的调用的已知情况，用于进度行。
fn describe_interruption(state: Interruption) -> &'static str {
    match state {
        Interruption::Started => "started, result unknown",
        Interruption::StartUnknown => "start not recorded, result unknown",
        Interruption::NotStarted => "not started",
        Interruption::ReadOnly => "read-only, no result",
    }
}

/// 把自纪元以来的 `ms` 转成时间；历法容纳不了时为 `None`：超出 `i64`，或晚于
/// `jiff::Timestamp::MAX`（9999 年末），没有记录会有这样的时间。调用方此时不显示时间，
/// 而不是显示错误的时间。
pub(crate) fn utc_time(ms: u64) -> Option<jiff::Timestamp> {
    i64::try_from(ms)
        .ok()
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
}

/// 自纪元以来的 `ms` 按本地时间显示，供人阅读（[`utc_time`]）。找不到系统时区时以 UTC 显示。
pub(crate) fn local_time(ms: u64) -> Option<String> {
    utc_time(ms).map(|time| {
        time.to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime(LOCAL_TIME_FORMAT)
            .to_string()
    })
}

/// `text` 的第一个非空行，最多 [`PROMPT_PREVIEW_CHARS`] 个字符，省略的部分用省略号表示，
/// 控制字符改为可见形式。
pub(crate) fn preview_text(text: &str) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
    let mut shown: String = line.chars().take(PROMPT_PREVIEW_CHARS).collect();
    if line.chars().count() > PROMPT_PREVIEW_CHARS || text.trim().lines().count() > 1 {
        shown.push('…');
    }
    visible(&shown)
}

/// 转义控制字符（包括双向覆盖字符），让来自模型、工具或服务器的文本无法操控终端。
pub(crate) fn visible(text: &str) -> String {
    let mut visible = String::with_capacity(text.len());
    for c in text.chars() {
        if (c.is_control() && c != '\n' && c != '\t')
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            visible.extend(c.escape_debug());
        } else {
            visible.push(c);
        }
    }
    visible
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_time_past_what_the_calendar_holds_is_none() {
        let last = u64::try_from(jiff::Timestamp::MAX.as_millisecond()).unwrap();
        assert!(utc_time(last).is_some());
        assert_eq!(utc_time(last + 1), None);
        assert_eq!(utc_time(u64::MAX), None);
    }

    #[test]
    fn a_local_time_is_shown_to_the_minute() {
        let shown = local_time(0).unwrap();
        let shape: String = shown
            .chars()
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect();
        assert_eq!(shape, "0000-00-00 00:00", "{shown}");
    }

    #[test]
    fn escapes_terminal_controls_and_bidi_markers_but_preserves_normal_unicode() {
        let text = visible("你好\n\t\u{1b}[2J\r\u{202e}cmd");
        assert!(text.starts_with("你好\n\t"));
        assert!(text.contains("\\u{1b}"));
        assert!(text.contains("\\r"));
        assert!(text.contains("\\u{202e}"));
        assert!(!text.contains('\u{1b}'));
    }

    #[test]
    fn a_call_is_described_by_its_main_argument_or_its_json() {
        assert_eq!(
            describe_call("bash", &json!({"command": "ls -la\nwc -l", "timeout": 5})),
            "bash: ls -la wc -l"
        );
        assert_eq!(
            describe_call("read_file", &json!({"path": "src/main.rs"})),
            "read_file: src/main.rs"
        );
        assert_eq!(
            describe_call(
                "grep",
                &json!({"pattern": "fn main", "path": "src", "ignoreCase": true})
            ),
            "grep: fn main path=src"
        );
        assert_eq!(describe_call("ls", &json!({})), "ls: {}");
        assert_eq!(
            describe_call("prom__query", &json!({"query": "up"})),
            "prom__query: {\"query\":\"up\"}"
        );
        assert_eq!(
            describe_call("bash", &json!("not an object")),
            "bash: \"not an object\""
        );
    }

    #[test]
    fn a_call_that_starts_is_shown_by_its_label() {
        let started = EventKind::ToolExecutionStart {
            tool_call_id: "c1".into(),
            tool_name: "bash".into(),
            args: json!({"command": "ls -la", "timeoutSecs": 5}),
        };
        let line = progress_line(&started).map(|(_, line)| line);
        assert_eq!(line.as_deref(), Some("[tool] bash: ls -la"));
    }

    #[test]
    fn a_label_is_the_description_cut_short() {
        assert_eq!(call_label("bash", &json!({"command": "ls -la"})), "bash: ls -la");
        let long = call_label("bash", &json!({"command": "x".repeat(LABEL_CHARS)}));
        assert_eq!(long, format!("bash: {}...", "x".repeat(LABEL_CHARS - "bash: ".len())));
    }

    // 字段保持发送时的顺序：根目录的 `Cargo.toml` 开启了 serde_json 的 `preserve_order`。
    #[test]
    fn a_multi_line_label_field_is_listed_again_line_by_line() {
        // 标签把它放在一行内，第二条命令在那里会被当作参数。
        assert_eq!(
            describe_arguments(&json!({"command": "cat README.md\nrm -rf ~/.ssh"})),
            ["command (2 line(s)):", "    cat README.md", "    rm -rf ~/.ssh"]
        );
    }

    #[test]
    fn arguments_left_out_of_the_label_are_listed_readably() {
        assert_eq!(
            describe_arguments(&json!({"command": "ls", "timeout": 5})),
            ["timeout: 5"]
        );
        assert_eq!(describe_arguments(&json!({"command": "ls"})), Vec::<String>::new());
        assert_eq!(
            describe_arguments(&json!({"pattern": "x", "path": "src", "limit": 5})),
            ["limit: 5"]
        );
        assert_eq!(
            describe_arguments(&json!({"path": "notes.txt", "content": "one\ntwo\n"})),
            ["content (2 line(s)):", "    one", "    two"]
        );
        assert_eq!(
            describe_arguments(&json!({"path": "a.rs", "edits": [{"oldText": "x", "newText": "y\u{1b}"}]})),
            ["edits[0].oldText: x", "edits[0].newText: y\\u{1b}"]
        );
        assert_eq!(
            describe_arguments(&json!({"query": "up", "flags": [], "extra": {}, "on": true, "n": null})),
            ["query: up", "flags: []", "extra: {}", "on: true", "n: null"]
        );
        assert_eq!(describe_arguments(&json!("text")), ["arguments: text"]);
        let long = "x".repeat(INLINE_CHARS + 1);
        assert_eq!(
            describe_arguments(&json!({"note": long})),
            ["note (1 line(s)):".to_string(), format!("    {long}")]
        );
        let tall = (0..BLOCK_LINES + 2)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let lines = describe_arguments(&json!({"content": tall}));
        assert_eq!(lines.len(), BLOCK_LINES + 2);
        assert_eq!(lines[BLOCK_LINES + 1], "    … 2 more line(s) not shown");
    }
}
