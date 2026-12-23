//! 流式的终端输出。模型文本渲染时去掉可执行的控制码。

use std::collections::HashMap;
use std::io::IsTerminal;
use std::sync::Mutex;
use std::time::Duration;

use zx_ai::{
    AssistantMessage, ContentBlock, Delta, Message, Role, StopReason, ToolCall, ToolResultMessage, Usage, UserMessage,
};
use zx_core::compaction;
use zx_core::compaction::Outcome;
use zx_core::events::{Event, EventKind, RunReport};
use zx_util::sync::lock;
use zx_util::text::{amount, clip};

use super::term::{Style, Terminal, Tone, elapsed_text};
use crate::cli::{ColorArg, OutputMode};
use crate::process::{print_event, print_json_line};
use crate::render::{Severity, answer_end_line, call_label, patch_of, progress_line, visible};

/// 工具结果在其 `[tool]` 行下显示的行数。
const PREVIEW_LINES: usize = 3;
/// 补丁在其 `[tool]` 行下显示的行数：修改值得比结果多显示一些。
const PATCH_PREVIEW_LINES: usize = 20;
/// 预览的每一行保留的字符数。
const LINE_PREVIEW_CHARS: usize = 120;
/// 对话至今的用量，供 `/status` 显示。
#[derive(Clone, Copy, Default)]
pub(super) struct Totals {
    pub(super) turns: u64,
    pub(super) requests: u64,
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) cached_tokens: u64,
    /// 有价格的响应的成本；还没有这样的响应时为 `None`。
    pub(super) total_cost: Option<f64>,
}

impl Totals {
    /// 计入回合或摘要的 `requests` 次模型请求及其用量。
    fn count(&mut self, requests: u32, usage: &Usage) {
        self.requests = self.requests.saturating_add(u64::from(requests));
        self.input_tokens = self.input_tokens.saturating_add(usage.input);
        self.output_tokens = self.output_tokens.saturating_add(usage.output);
        self.cached_tokens = self.cached_tokens.saturating_add(usage.cache_read);
        if let Some(cost) = usage.total_cost {
            self.total_cost = Some(self.total_cost.unwrap_or(0.0) + cost);
        }
    }
}

struct TextState {
    terminal: Terminal,
    /// 最近一个回答中的工具调用，按调用编号存放，附上用于其结果行的标签。
    labels: HashMap<String, String>,
    wrote_text: bool,
    totals: Totals,
    /// 本次运行中最后输出的模型错误，这样重试行就不必重复它。
    last_error: Option<String>,
    /// 开始后失败的摘要的错误，发生时已输出，所以摘要的报告不必重复。
    compaction_error: Option<String>,
}

pub(super) struct Output {
    mode: OutputMode,
    text: Mutex<TextState>,
}

impl Output {
    pub(super) fn new(mode: OutputMode, color: ColorArg) -> Self {
        let style = match color {
            ColorArg::Auto => Style::auto(std::io::stderr().is_terminal()),
            ColorArg::Always => Style::new(true),
            ColorArg::Never => Style::new(false),
        };
        let spaced = std::io::stdout().is_terminal();
        Self {
            mode,
            text: Mutex::new(TextState {
                terminal: Terminal::new(style, spaced),
                labels: HashMap::new(),
                wrote_text: false,
                totals: Totals::default(),
                last_error: None,
                compaction_error: None,
            }),
        }
    }

    pub(super) fn style(&self) -> Style {
        lock(&self.text).terminal.style()
    }

    /// stderr 上的一行事务性信息。
    pub(super) fn line(&self, tone: Tone, text: &str) {
        lock(&self.text).terminal.line(tone, text);
    }

    pub(super) fn prompt(&self, text: &str) {
        lock(&self.text).terminal.prompt(text);
    }

    /// 显示在输入提示符之后的文本，就像用户输入的一样。
    pub(super) fn echo(&self, text: &str) {
        lock(&self.text).terminal.echo(text);
    }

    /// 终端回显了用户输入的一行。
    pub(super) fn input_echoed(&self) {
        lock(&self.text).terminal.input_echoed();
    }

    /// 进程退出前结束未完成的行。
    pub(super) fn finish(&self) {
        lock(&self.text).terminal.finish();
    }

    pub(super) fn totals(&self) -> Totals {
        lock(&self.text).totals
    }

    pub(super) fn reset_totals(&self) {
        lock(&self.text).totals = Totals::default();
    }

    pub(super) fn report(&self, report: &RunReport, elapsed: Duration) {
        match self.mode {
            // 已写出的 `run_end` 事件带有报告。
            OutputMode::Jsonl | OutputMode::JsonlDeltas => {}
            OutputMode::Text => {
                let mut state = lock(&self.text);
                state.totals.turns = state.totals.turns.saturating_add(1);
                state.totals.count(report.model_requests, &report.usage);
                if let Some(error) = &report.error {
                    state.terminal.line(Tone::Error, &format!("[chat] {}", visible(error)));
                }
                state.terminal.line(Tone::Dim, &turn_line(report, elapsed));
            }
        }
    }

    pub(super) fn compaction_report(&self, report: &compaction::Report) {
        match self.mode {
            OutputMode::Jsonl | OutputMode::JsonlDeltas => {
                print_json_line(&serde_json::json!({"type":"compaction_report","report":report}))
            }
            OutputMode::Text => {
                let mut state = lock(&self.text);
                // 不论摘要是否被保留，摘要请求都已花费。
                state.totals.count(report.requests, &report.usage);
                let printed = state.compaction_error.take();
                match report.outcome {
                    Outcome::Noop => state
                        .terminal
                        .line(Tone::Dim, "[compact] no eligible old messages to summarize"),
                    Outcome::Completed => state.terminal.line(
                        Tone::Dim,
                        &format!(
                            "[compact] requests={} tokens={}",
                            report.requests, report.usage.total_tokens
                        ),
                    ),
                    // 开始后失败的摘要在失败发生时已说明原因。
                    Outcome::Failed | Outcome::Cancelled => {
                        if let Some(error) = &report.error
                            && printed.as_ref() != Some(error)
                        {
                            state
                                .terminal
                                .line(Tone::Error, &format!("[compact] {}", visible(error)));
                        }
                    }
                }
            }
        }
    }
}

/// 结束回答：没有流式输出过的文本、其调用的标签，以及它是如何结束的。
fn answer_ended(state: &mut TextState, message: &AssistantMessage) {
    let text = message.text();
    if !state.wrote_text && !text.is_empty() {
        state.terminal.answer_text(&visible(&text));
    }
    state.terminal.end_answer();
    for block in &message.content {
        if let ContentBlock::ToolCall(ToolCall {
            id, name, arguments, ..
        }) = block
        {
            state.labels.insert(id.clone(), call_label(name, arguments));
        }
    }
    if let Some(error) = &message.error_message {
        state.last_error = Some(error.clone());
    }
    // 被取消的请求只报告一次，随运行的报告一起。
    if message.stop_reason != StopReason::Aborted
        && let Some((severity, line)) = answer_end_line(message)
    {
        state.terminal.line(tone(severity), &line);
    }
}

/// 说明调用如何结束的一行，然后预览它返回的内容。
fn tool_result(state: &mut TextState, result: &ToolResultMessage) {
    let label = state
        .labels
        .remove(&result.tool_call_id)
        .unwrap_or_else(|| visible(&result.tool_name));
    let style = state.terminal.style();
    let status = if result.is_error {
        style.paint(Tone::Error, "error")
    } else {
        style.paint(Tone::Ok, "ok")
    };
    let duration = result.duration_ms.map(|ms| format!(" {ms}ms")).unwrap_or_default();
    let line = format!(
        "{} {label} -> {status}{}",
        style.paint(Tone::Dim, "[tool]"),
        style.paint(Tone::Dim, &duration)
    );
    state.terminal.line(Tone::Plain, &line);
    for line in preview(result, style) {
        state.terminal.line(Tone::Plain, &format!("    {line}"));
    }
}

/// chat 没有专门显示方式的事件：像 `run` 那样输出。
fn progress(state: &mut TextState, event: &EventKind) {
    if let Some((severity, line)) = progress_line(event) {
        state.terminal.line(tone(severity), &line);
    }
}

/// 扩展发送并要求显示的消息：先是它的类型，然后预览其内容。
fn custom_message(state: &mut TextState, custom_type: &str, content: &str) {
    let style = state.terminal.style();
    state.terminal.line(Tone::Dim, &format!("[{}]", visible(custom_type)));
    for line in limited(content, PREVIEW_LINES, style, |_| Tone::Plain) {
        state.terminal.line(Tone::Plain, &format!("  {line}"));
    }
}

impl Output {
    /// 显示进行中运行的 `event`。
    pub(super) fn emit(&self, event: &Event) {
        if self.mode != OutputMode::Text {
            print_event(event, self.mode);
            return;
        }
        let mut state = lock(&self.text);
        match &event.event {
            EventKind::RunStart { .. } => state.last_error = None,
            EventKind::MessageStart { role: Role::Assistant } => state.wrote_text = false,
            EventKind::MessageUpdate {
                delta: Delta::Text { text },
            } => {
                state.terminal.answer_text(&visible(text));
                state.wrote_text = true;
            }
            EventKind::MessageEnd {
                message: Message::Assistant(message),
                ..
            } => answer_ended(&mut state, message),
            EventKind::MessageEnd {
                message: Message::ToolResult(result),
                ..
            } => tool_result(&mut state, result),
            // 扩展发送的消息，在它要求时显示（pi: `display`）。
            EventKind::MessageEnd {
                message: Message::User(UserMessage { content, .. }),
                custom: Some(info),
                ..
            } if info.display => custom_message(&mut state, &info.custom_type, content),
            // 随后的结果行会说明调用如何结束。
            EventKind::ToolExecutionStart { .. } | EventKind::ToolExecutionEnd { .. } => {}
            // 失败的响应刚刚说过错误：重试不必重复。
            EventKind::RetryScheduled {
                retry,
                max_retries,
                delay_ms,
                error,
            } if state.last_error.as_ref() == Some(error) => {
                let line = format!("[retry] {retry}/{max_retries} in {delay_ms}ms (same error)");
                state.terminal.line(Tone::Warn, &line);
            }
            // 随后的摘要报告不必重复这个错误。
            EventKind::CompactionFailed { error, .. } => {
                state.compaction_error = Some(error.clone());
                progress(&mut state, &event.event);
            }
            // 其他事件都像 `run` 那样输出；`progress_line` 涵盖所有事件。
            other => progress(&mut state, other),
        }
    }
}

/// 结束回合的一行：请求数、重试数、provider 报告了 token 时的 token 数，以及耗时。
fn turn_line(report: &RunReport, elapsed: Duration) -> String {
    let requests = format!("{} request(s)", report.model_requests);
    // `retry(s)` 不是一个词：唯独这个计数按数量写出单复数。
    let retries = match report.retries {
        0 => String::new(),
        1 => " · 1 retry".to_string(),
        n => format!(" · {n} retries"),
    };
    // 两者都为零表示 provider 没有发送用量，或请求被取消了。
    let usage = if report.usage.input == 0 && report.usage.output == 0 {
        String::new()
    } else {
        let cached = match report.usage.cache_read {
            0 => String::new(),
            n => format!(" · {n} cached"),
        };
        format!(" · {} in · {} out{cached}", report.usage.input, report.usage.output)
    };
    let cost = report.usage.total_cost.map(cost_part).unwrap_or_default();
    format!("[turn] {requests}{retries}{usage}{cost} · {}", elapsed_text(elapsed))
}

/// ` · cost 0.0123`，单位与价格相同，按 [`amount`] 显示金额的方式显示。
pub(super) fn cost_part(total_cost: f64) -> String {
    format!(" · cost {}", amount(total_cost))
}

/// 结果行下显示的着色的行：工具在详情里放了补丁（`edit_file` 改了什么）时取补丁的前几行，
/// 否则取其文本的前几行。
fn preview(result: &ToolResultMessage, style: Style) -> Vec<String> {
    match patch_of(&result.tool_name, result.details.as_ref()) {
        Some(patch) => limited(patch, PATCH_PREVIEW_LINES, style, |line| {
            // unified diff：增加与删除的行突出显示，头部与上下文行不突出。
            if line.starts_with('+') && !line.starts_with("+++") {
                Tone::Ok
            } else if line.starts_with('-') && !line.starts_with("---") {
                Tone::Error
            } else {
                Tone::Dim
            }
        }),
        None => limited(&result.content, PREVIEW_LINES, style, |_| Tone::Dim),
    }
}

/// `text` 的前 `max_lines` 行，每行截短并着色，然后说明还有多少行。
fn limited(text: &str, max_lines: usize, style: Style, tone: impl Fn(&str) -> Tone) -> Vec<String> {
    let total = text.lines().count();
    let mut lines: Vec<String> = text
        .lines()
        .take(max_lines)
        .map(|line| style.paint(tone(line), &clip(&visible(line), LINE_PREVIEW_CHARS)))
        .collect();
    if total > max_lines {
        lines.push(style.paint(Tone::Dim, &format!("… {} more line(s)", total - max_lines)));
    }
    lines
}

/// 按严重程度决定一行的色调：进度信息显示为暗色。
fn tone(severity: Severity) -> Tone {
    match severity {
        Severity::Info => Tone::Dim,
        Severity::Warn => Tone::Warn,
        Severity::Error => Tone::Error,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use zx_app::builtin::tools::{EDIT_FILE, PATCH_DETAIL};
    use zx_core::events::RunOutcome;

    use super::*;
    use crate::test_support;

    #[test]
    fn the_turn_line_omits_tokens_the_provider_did_not_report() {
        let mut report = RunReport {
            model_requests: 2,
            retries: 1,
            ..test_support::report(RunOutcome::Completed)
        };
        assert_eq!(
            turn_line(&report, Duration::from_millis(600)),
            "[turn] 2 request(s) · 1 retry · 0.6s"
        );
        report.usage.input = 30;
        report.usage.output = 15;
        report.usage.cache_read = 10;
        report.retries = 0;
        report.model_requests = 1;
        assert_eq!(
            turn_line(&report, Duration::from_secs(12)),
            "[turn] 1 request(s) · 30 in · 15 out · 10 cached · 12s"
        );
    }

    fn result(content: &str, details: Option<Value>) -> ToolResultMessage {
        ToolResultMessage {
            tool_call_id: "c".into(),
            tool_name: "t".into(),
            content: content.into(),
            images: Vec::new(),
            is_error: false,
            timestamp: 0,
            duration_ms: None,
            details,
            usage: None,
        }
    }

    #[test]
    fn previews_show_the_first_lines_and_count_the_rest() {
        let plain = Style::new(false);
        assert_eq!(preview(&result("", None), plain), Vec::<String>::new());
        assert_eq!(preview(&result("one\ntwo", None), plain), ["one", "two"]);
        let long = format!("{}\nb\nc\nd\ne", "a".repeat(LINE_PREVIEW_CHARS + 1));
        let lines = preview(&result(&long, None), plain);
        assert_eq!(lines.len(), PREVIEW_LINES + 1);
        assert_eq!(lines[0].chars().count(), LINE_PREVIEW_CHARS + 3, "{}", lines[0]);
        assert_eq!(lines[3], "… 2 more line(s)");
        assert_eq!(preview(&result("\u{1b}[2Jx", None), plain), ["\\u{1b}[2Jx"]);
    }

    #[test]
    fn a_patch_in_the_details_is_previewed_instead_of_the_text_with_changes_colored() {
        let patch = "--- f\n+++ f\n@@ -1,2 +1,2 @@\n-old\n+new\n same\n";
        let message = ToolResultMessage {
            tool_name: EDIT_FILE.into(),
            ..result(
                "Replaced 1 block in f.",
                Some(json!({PATCH_DETAIL: patch, "path": "f"})),
            )
        };
        assert_eq!(
            preview(&message, Style::new(false)),
            ["--- f", "+++ f", "@@ -1,2 +1,2 @@", "-old", "+new", " same"]
        );
        let colored = preview(&message, Style::new(true));
        assert_eq!(colored[0], "\x1b[2m--- f\x1b[0m");
        assert_eq!(colored[3], "\x1b[31m-old\x1b[0m");
        assert_eq!(colored[4], "\x1b[32m+new\x1b[0m");
    }
}
