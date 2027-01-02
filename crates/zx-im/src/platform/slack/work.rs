//! 工作卡片在 Slack 里的样子：各步是一个 `plan` block，可以展开看详情；进行中时下面有停止按钮。

use serde_json::{Value, json};
use zx_util::text::clip;

use super::STOP_ACTION;
use super::events::{button, escape, section};
use crate::{WorkCard, WorkState, WorkStep};

/// `plan` block 最多容纳的任务数；更多时只显示最近的。
const MAX_TASKS: usize = 50;
/// 一步的详情最多多少个字符：一眼能看完；完整的在会话里。
const MAX_DETAILS_CHARS: usize = 1000;

/// 卡片 `card` 的各个 block，停止按钮写着 `stop`，点击时带回 `value`。
pub(super) fn blocks(card: &WorkCard, stop: &str, value: &str) -> Value {
    let mut blocks = vec![if card.steps.is_empty() {
        section(&escape(&card.title))
    } else {
        plan(card)
    }];
    if card.state == WorkState::Running {
        blocks.push(json!({"type": "actions", "elements": [button(stop, STOP_ACTION, value, None)]}));
    }
    Value::Array(blocks)
}

fn plan(card: &WorkCard) -> Value {
    let last = card.steps.len() - 1;
    let status = |at: usize| match card.state {
        WorkState::Running if at == last => "in_progress",
        WorkState::Stopped if at == last => "error",
        WorkState::Running | WorkState::Stopped | WorkState::Done => "complete",
    };
    let task = |(at, step): (usize, &WorkStep)| {
        let details = clip(&step.details, MAX_DETAILS_CHARS);
        json!({
            "task_id": at.to_string(),
            "title": step.title,
            "status": status(at),
            "details": {
                "type": "rich_text",
                "elements": [{"type": "rich_text_preformatted", "elements": [{"type": "text", "text": details}]}],
            },
        })
    };
    let shown = card
        .steps
        .iter()
        .enumerate()
        .skip(card.steps.len().saturating_sub(MAX_TASKS));
    json!({"type": "plan", "title": card.title, "tasks": shown.map(task).collect::<Vec<Value>>()})
}
