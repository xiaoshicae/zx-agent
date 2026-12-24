//! 各子命令共用的进程相关部分：退出码、stdout 上的 JSON 行，以及子命令在 stderr
//! 上关于停止信号（由 `zx_app::shutdown` 执行）与追踪导出（由 `zx_app::otel` 执行）要说的话。

use anyhow::Result;
use tokio_util::sync::CancellationToken;
use zx_app::config::Config;
use zx_app::otel;
use zx_app::otel::Telemetry;
use zx_app::shutdown::spawn_signal_handler;
use zx_core::events::{Budget, Event, EventKind, RunOutcome};
use zx_util::stdio::{eprint_line, print_line};

use crate::render::visible;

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

/// 环境没有指明服务名时，追踪数据的 `service.name`：程序的名字。
const SERVICE_NAME: &str = "zx-agent";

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

/// 把每个事件写成 stdout 上的一行 JSON。
pub(crate) struct JsonlEvents {
    pub(crate) deltas: bool,
}

impl JsonlEvents {
    pub(crate) fn emit(&self, event: &Event) {
        if !self.deltas && matches!(event.event, EventKind::MessageUpdate { .. }) {
            return;
        }
        print_json_line(event);
    }
}

/// 运行子命令 `body`，带上 [`otel::with_telemetry`] 的追踪导出，经 config.toml 的代理发送：
/// 导出追踪数据时在 stderr 上说明，没能全部导出时在 `body` 返回后说明原因。遥测从不改变退出码。
///
/// `body` 得到读好的环境配置。导出器拒绝的端点是配置错误，在 `body` 开始前报告，
/// 无法读取的 config.toml 也一样。
pub(crate) async fn with_telemetry<B>(body: B) -> Result<u8>
where
    B: AsyncFnOnce(Config, Option<&Telemetry>) -> Result<u8>,
{
    let config = Config::from_environment()?;
    let proxy = config.proxy.clone();
    let (code, exported) = otel::with_telemetry(SERVICE_NAME, &proxy, async move |telemetry: Option<&Telemetry>| {
        if telemetry.is_some() {
            eprint_line(otel::EXPORT_NOTICE);
        }
        body(config, telemetry).await
    })
    .await?;
    if let Err(error) = exported {
        // 错误中会引用收集器的回答。
        eprint_line(&visible(&format!("[otel] {error:#}")));
    }
    code
}
