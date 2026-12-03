//! Text about calls, events and sessions for a terminal, a log or a client, shared by run,
//! chat, acp and the session listing. Names, arguments and errors come from models, tools and servers, so
//! nothing printed here can drive the terminal.

use serde_json::Value;
use zx_agent::ai::{AssistantMessage, StopReason};
use zx_agent::builtin::tools::{EDIT_FILE, PATCH_DETAIL, WRITE_FILE};
use zx_agent::events::{EventKind, Interruption};
use zx_util::text::clip;

/// Characters of an argument string shown inline in an approval; longer or multi-line ones
/// become indented blocks.
const INLINE_CHARS: usize = 80;
/// Lines of one argument string shown in an approval. The rest is counted, so a person
/// knows what was not shown before approving.
const BLOCK_LINES: usize = 60;
/// Argument fields that say what a call does, shown instead of the whole JSON: the first
/// one present is the call's main value, the others follow as `name=value`.
const LABEL_FIELDS: [&str; 3] = ["command", "pattern", "path"];
/// Characters of a call's label on a progress or result line, or as a client's title;
/// approvals show everything.
const LABEL_CHARS: usize = 80;
/// Characters of a session's name or first prompt shown in a listing or as a client's title.
const PROMPT_PREVIEW_CHARS: usize = 60;
/// How a time is shown to a person, in a listing or a banner: to the minute.
const LOCAL_TIME_FORMAT: &str = "%Y-%m-%d %H:%M";

/// [`describe_call`] cut to [`LABEL_CHARS`], for a line that lists the call.
pub(crate) fn call_label(name: &str, args: &Value) -> String {
    clip(&describe_call(name, args), LABEL_CHARS)
}

/// `name: <main argument> other=value`, or `name: <arguments as JSON>`; nothing is cut,
/// control characters are escaped and a multi-line command stays on one line, which
/// [`describe_arguments`] lists again line by line.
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

/// The label fields `args` carries as strings, in [`LABEL_FIELDS`] order.
fn label_fields(args: &Value) -> impl Iterator<Item = (&'static str, &str)> {
    LABEL_FIELDS.iter().filter_map(move |field| {
        args.as_object()
            .and_then(|fields| fields.get(*field))
            .and_then(Value::as_str)
            .map(|value| (*field, value))
    })
}

/// The arguments [`describe_call`] left out or put on one line, readable: scalars inline,
/// long or multi-line strings as indented blocks with their line count, arrays and objects by
/// path. Nothing is escaped as JSON, so a file to be written looks like the file.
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
                    describe_value(key, value, &mut lines);
                }
            }
        }
        None => describe_value("arguments", args, &mut lines),
    }
    lines
}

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
                describe_value(&format!("{path}.{key}"), item, lines);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => lines.push(format!("{path}: {value}")),
    }
}

/// The unified patch in the details of a result of the call `tool_name`, when the call was
/// [`EDIT_FILE`]'s or one of [`WRITE_FILE`] that replaced a text file: what it changed, shown
/// in place of the text the model received.
pub(crate) fn patch_of<'a>(tool_name: &str, details: Option<&'a Value>) -> Option<&'a str> {
    if ![EDIT_FILE, WRITE_FILE].contains(&tool_name) {
        return None;
    }
    details?.get(PATCH_DETAIL)?.as_str()
}

/// How serious a line is, for a terminal that colors lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Severity {
    /// Progress and housekeeping.
    Info,
    /// A recoverable problem.
    Warn,
    /// A failure.
    Error,
}

/// The line about an answer that ended badly, with how serious that is: its error, or the
/// output token limit it hit.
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

/// The stderr line for `event` in text output, with how serious it is, shared by `run` and
/// chat. Names, arguments and errors come from the model, servers or hooks, so they are
/// escaped. Messages are left to each caller, which shows answers in its own way.
#[expect(clippy::too_many_lines, reason = "one arm per event variant")]
pub(crate) fn progress_line(event: &EventKind) -> Option<(Severity, String)> {
    let line = match event {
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
        EventKind::RetryScheduled {
            retry,
            max_retries,
            delay_ms,
            error,
        } => (
            Severity::Warn,
            format!("[retry] {retry}/{max_retries} in {delay_ms}ms: {}", visible(error)),
        ),
        EventKind::ContextOverflow { error } => (
            Severity::Warn,
            format!(
                "[overflow] context too long; compacting before another attempt: {}",
                visible(error)
            ),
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
        // The error names the hook and the phase: "<hook> after_tool failed: <reason>".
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
        | EventKind::ApprovalRequested { .. }
        | EventKind::ApprovalResolved { .. }
        | EventKind::StepEnd { .. }
        | EventKind::AttemptEnd { .. }
        | EventKind::ContextEdited { .. } => return None,
    };
    Some(line)
}

/// What is known about a call that an interrupted run left without a result, for a
/// progress line.
fn describe_interruption(state: Interruption) -> &'static str {
    match state {
        Interruption::Started => "started, result unknown",
        Interruption::StartUnknown => "start not recorded, result unknown",
        Interruption::NotStarted => "not started",
        Interruption::ReadOnly => "read-only, no result",
    }
}

/// `ms` since the epoch as a time, or `None` for one the calendar cannot hold: beyond `i64`,
/// or after `jiff::Timestamp::MAX`, late in the year 9999, which no record holds. A caller
/// then shows no time rather than a wrong one.
pub(crate) fn utc_time(ms: u64) -> Option<jiff::Timestamp> {
    i64::try_from(ms)
        .ok()
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
}

/// `ms` since the epoch in local time, as a person reads it ([`utc_time`]). Where the system's
/// time zone cannot be found, the time is shown in UTC.
pub(crate) fn local_time(ms: u64) -> Option<String> {
    utc_time(ms).map(|time| {
        time.to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime(LOCAL_TIME_FORMAT)
            .to_string()
    })
}

/// The first non-empty line of `text`, at most [`PROMPT_PREVIEW_CHARS`] characters, with an
/// ellipsis for what is left out and control characters made visible.
pub(crate) fn preview_text(text: &str) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
    let mut shown: String = line.chars().take(PROMPT_PREVIEW_CHARS).collect();
    if line.chars().count() > PROMPT_PREVIEW_CHARS || text.trim().lines().count() > 1 {
        shown.push('…');
    }
    visible(&shown)
}

/// Escape control characters, including bidirectional overrides, so that text from models,
/// tools or servers cannot drive the terminal.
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

    // Fields keep the order they were sent in: the root `Cargo.toml` turns on serde_json's
    // `preserve_order`.
    #[test]
    fn a_multi_line_label_field_is_listed_again_line_by_line() {
        // The label puts it on one line, where a second command would read as arguments.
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
