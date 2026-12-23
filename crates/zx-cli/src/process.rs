//! 各子命令共用的进程相关部分：退出码、停止信号（由 `zx_app::shutdown` 监听），以及 stdout 上的 JSON 行。

use tokio_util::sync::CancellationToken;
use zx_app::shutdown::spawn_signal_handler;
use zx_core::events::{Budget, Event, EventKind, RunOutcome};
use zx_util::stdio::{eprint_line, print_line};

use crate::cli::OutputMode;

/// 退出码，让调度器不必解析输出就能作出反应。
pub(crate) const EXIT_COMPLETED: u8 = 0;
pub(crate) const EXIT_ERROR: u8 = 1;
pub(crate) const EXIT_USAGE: u8 = 2;
const EXIT_MODEL_REQUEST_LIMIT: u8 = 3;
const EXIT_TIMEOUT: u8 = 4;
pub(crate) const EXIT_CANCELLED: u8 = 5;
const EXIT_TRUNCATED: u8 = 6;
const EXIT_TOKEN_BUDGET: u8 = 7;
const EXIT_COST_BUDGET: u8 = 8;
/// `run --fail-on-denied`：已完成，但有策略或审批拒绝了工具调用。
pub(crate) const EXIT_DENIED: u8 = 9;

/// 报告 `outcome` 的退出码。
pub(crate) fn exit_code(outcome: RunOutcome) -> u8 {
    match outcome {
        RunOutcome::Completed => EXIT_COMPLETED,
        RunOutcome::Failed => EXIT_ERROR,
        RunOutcome::BudgetExhausted { budget, .. } => match budget {
            Budget::ModelRequests => EXIT_MODEL_REQUEST_LIMIT,
            Budget::Tokens => EXIT_TOKEN_BUDGET,
            Budget::Cost => EXIT_COST_BUDGET,
        },
        RunOutcome::TimedOut => EXIT_TIMEOUT,
        RunOutcome::Cancelled => EXIT_CANCELLED,
        RunOutcome::Truncated => EXIT_TRUNCATED,
    }
}

/// SIGINT 与 SIGTERM 取消 `cancel`（[`spawn_signal_handler`]）。无法监听它们时，
/// 子命令照常进行（仍受自身上限的约束），并在 stderr 上说明。
pub(crate) fn cancel_on_signals(cancel: CancellationToken) {
    if let Err(error) = spawn_signal_handler(cancel) {
        eprint_line(&format!("zx-agent: cannot listen for shutdown signals: {error}"));
    }
}

/// 在 stdout 上输出一行 JSON。
pub(crate) fn print_json_line(value: &impl serde::Serialize) {
    // 事件与报告只含字符串、数字与 `serde_json::Value`，它们总能序列化。
    let Ok(line) = serde_json::to_string(value) else {
        return;
    };
    print_line(&line);
}

/// 把 `event` 写成 stdout 上的一行 JSON；流式增量只在 `mode` 要求时写。
pub(crate) fn print_event(event: &Event, mode: OutputMode) {
    if mode == OutputMode::JsonlDeltas || !matches!(event.event, EventKind::MessageUpdate { .. }) {
        print_json_line(event);
    }
}
