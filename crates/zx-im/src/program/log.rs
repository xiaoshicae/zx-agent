//! 操作日志：服务端的事件、通道遇到后仍继续运行的错误，以及程序对 im.toml 的重读，以 JSON 行写到
//! stdout，供运维人员的日志收集使用。

use std::sync::Arc;

use serde_json::{Map, Value, json};
use zx_core::events::RunOutcome;
use zx_util::stdio::print_line;
use zx_util::time::now_ms;

use crate::{ChatId, ErrorReport, ImError, RunEnd, RunRecord, ServerEvent, ServerSink, SessionKey};

/// 把 `platform` 的通道遇到后仍继续运行的错误报告为 `failed` 行，与服务端自己的一样。
pub(super) fn failure_log(platform: &str) -> ErrorReport {
    let platform = platform.to_string();
    Arc::new(move |error: &ImError| {
        let line = json!({"type": "failed", "platform": platform, "error": error.to_string(), "timeMs": now_ms()});
        print_line(&line.to_string());
    })
}

/// 记录一次 im.toml 重读替换了名单：带上聊天与审批人的数量。
pub(super) fn reloaded(served_chats: usize, approvers: usize) {
    let line = json!({"type": "reloaded", "chats": served_chats, "approvers": approvers, "timeMs": now_ms()});
    print_line(&line.to_string());
}

/// `deferred` 行对重读时未放进名单的聊天的说明。
const SERVICE_WAITS: &str =
    "serving the chat waits for a restart: its settings in [[chats]] are not the ones in effect";
/// `deferred` 行对文件改了其自己设置的已服务聊天的说明。
const SETTINGS_WAIT: &str =
    "its settings in [[chats]] change at a restart: the chat is served with the ones in effect until then";

/// 记录一次 im.toml 重读没有把 `platform` 上的聊天 `chat` 放进名单：文件新加了对它的服务，
/// 但给它的自己的设置与生效中的不同，所以重启后才服务。
pub(super) fn held_back(platform: &str, chat: &ChatId) {
    print_line(&deferred_line(platform, chat, SERVICE_WAITS).to_string());
}

/// 记录一次 im.toml 重读继续按生效中的自己的设置服务 `platform` 上的聊天 `chat`：文件改了这些设置，
/// 重启时才生效。
pub(super) fn settings_wait(platform: &str, chat: &ChatId) {
    print_line(&deferred_line(platform, chat, SETTINGS_WAIT).to_string());
}

/// `platform` 上聊天 `chat` 的 `deferred` 行：`change` 是一次 im.toml 重读在那里留到重启的内容。
fn deferred_line(platform: &str, chat: &ChatId, change: &str) -> Value {
    json!({"type": "deferred", "platform": platform, "chat": chat.0, "change": change, "timeMs": now_ms()})
}

/// 记录程序自身的失败，不属于任何平台或对话。
pub(super) fn failed(error: &str) {
    let line = json!({"type": "failed", "error": error, "timeMs": now_ms()});
    print_line(&line.to_string());
}

/// 日志行里对话 `key` 的位置：`platform`、`chat` 与 `thread`，私聊的 `thread` 为 `null`。
fn place(key: &SessionKey) -> Map<String, Value> {
    let mut place = Map::new();
    place.insert("platform".into(), json!(key.platform));
    place.insert("chat".into(), json!(key.at.chat.0));
    place.insert(
        "thread".into(),
        json!(key.at.thread.as_ref().map(|thread| thread.0.as_str())),
    );
    place
}

/// 关于对话 `key` 的 `kind` 类型的日志行：先是它的位置（[`place`]），再是对象 `fields`。
fn line(kind: &str, key: &SessionKey, fields: Value) -> Value {
    let mut line = Map::new();
    line.insert("type".into(), json!(kind));
    line.extend(place(key));
    if let Value::Object(fields) = fields {
        line.extend(fields);
    }
    Value::Object(line)
}

/// `record` 的 `run` 行：在哪里运行、如何结束、用了多少。
fn run_line(record: &RunRecord) -> Value {
    let usage = &record.usage;
    let mut fields = Map::new();
    insert_end(&mut fields, record.end);
    fields.insert("modelRequests".into(), json!(record.model_requests));
    fields.insert("inputTokens".into(), json!(usage.input));
    fields.insert("outputTokens".into(), json!(usage.output));
    fields.insert("cacheReadTokens".into(), json!(usage.cache_read));
    fields.insert("cacheWriteTokens".into(), json!(usage.cache_write));
    fields.insert("cost".into(), json!(usage.total_cost));
    fields.insert("durationMs".into(), json!(record.duration_ms));
    fields.insert("timeMs".into(), json!(now_ms()));
    line("run", &record.key, Value::Object(fields))
}

/// 向 `line` 写入这次运行是什么、如何结束（`end`）：`work`（`prompt` 或 `compaction`）、`outcome`，
/// 预算用尽时还有 `budget` 与 `truncated`。
fn insert_end(line: &mut Map<String, Value>, end: RunEnd) {
    match end {
        RunEnd::Prompt(outcome) => {
            line.insert("work".into(), json!("prompt"));
            line.insert("outcome".into(), json!(outcome.name()));
            if let RunOutcome::BudgetExhausted { budget, truncated } = outcome {
                line.insert("budget".into(), json!(budget.name()));
                line.insert("truncated".into(), json!(truncated));
            }
        }
        RunEnd::Compaction(outcome) => {
            line.insert("work".into(), json!("compaction"));
            line.insert("outcome".into(), json!(outcome));
        }
    }
}

/// 把服务端的事件以 JSON 行写到 stdout，供运维人员的日志收集使用。
pub(super) struct Log;

impl ServerSink for Log {
    fn emit(&self, event: &ServerEvent) {
        let line = match event {
            ServerEvent::Approval(record) => line(
                "approval",
                &record.key,
                json!({
                    "toolCallId": record.tool_call_id,
                    "tool": record.tool,
                    "approvalId": record.approval_id.as_ref().map(|id| id.0.as_str()),
                    "user": record.user.as_ref().map(|user| user.0.as_str()),
                    "result": record.result,
                    "endedMs": record.ended_ms,
                }),
            ),
            ServerEvent::Released { key } => line("released", key, json!({"timeMs": now_ms()})),
            ServerEvent::Unauthorized { key, user } => {
                line("unauthorized", key, json!({"user": user.0, "timeMs": now_ms()}))
            }
            ServerEvent::Triggered { key, source } => {
                line("triggered", key, json!({"source": source, "timeMs": now_ms()}))
            }
            // 有对话时，对话写在错误之后。
            ServerEvent::Failed { key, error } => {
                let mut line = json!({"type": "failed", "error": error, "timeMs": now_ms()});
                if let (Some(key), Value::Object(fields)) = (key, &mut line) {
                    fields.extend(place(key));
                }
                line
            }
            ServerEvent::Ran(record) => run_line(record),
            ServerEvent::WorktreeRemoved { key, path } => line(
                "worktree_removed",
                key,
                json!({"path": path.display().to_string(), "timeMs": now_ms()}),
            ),
        };
        print_line(&line.to_string());
    }
}

#[cfg(test)]
mod tests {
    use zx_ai::Usage;
    use zx_core::compaction;
    use zx_core::events::Budget;

    use super::*;
    use crate::{Destination, ThreadId};

    /// slack:C1 某个线程中以 `end` 结束的一次运行。
    fn record(end: RunEnd) -> RunRecord {
        RunRecord {
            key: SessionKey {
                platform: "slack".into(),
                at: Destination {
                    chat: ChatId("C1".into()),
                    thread: Some(ThreadId("t1".into())),
                },
            },
            end,
            model_requests: 3,
            usage: Usage {
                input: 100,
                output: 20,
                cache_read: 50,
                total_cost: Some(0.25),
                ..Usage::default()
            },
            duration_ms: 1500,
        }
    }

    #[test]
    fn a_run_line_says_where_the_run_was_how_it_ended_and_what_it_used() {
        let exhausted = RunOutcome::BudgetExhausted {
            budget: Budget::Cost,
            truncated: false,
        };
        let mut line = run_line(&record(RunEnd::Prompt(exhausted)));
        let time = line.as_object_mut().unwrap().remove("timeMs").unwrap();
        assert!(time.as_u64().unwrap() > 0);
        assert_eq!(
            line,
            json!({
                "type": "run", "platform": "slack", "chat": "C1", "thread": "t1",
                "work": "prompt", "outcome": "budget_exhausted", "budget": "cost_budget", "truncated": false,
                "modelRequests": 3, "inputTokens": 100, "outputTokens": 20, "cacheReadTokens": 50,
                "cacheWriteTokens": 0, "cost": 0.25, "durationMs": 1500,
            })
        );
        let summary = run_line(&record(RunEnd::Compaction(compaction::Outcome::Noop)));
        assert_eq!(
            (&summary["work"], &summary["outcome"], summary.get("budget")),
            (&json!("compaction"), &json!("noop"), None)
        );
    }

    #[test]
    fn a_deferred_line_names_the_chat_and_says_what_waits_for_a_restart() {
        let mut line = deferred_line("slack", &ChatId("C2".into()), SERVICE_WAITS);
        let time = line.as_object_mut().unwrap().remove("timeMs").unwrap();
        assert!(time.as_u64().unwrap() > 0);
        assert_eq!(
            line,
            json!({"type": "deferred", "platform": "slack", "chat": "C2", "change": SERVICE_WAITS})
        );
    }
}
