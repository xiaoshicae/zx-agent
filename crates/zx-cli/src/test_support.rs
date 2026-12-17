//! 几个模块的单元测试共用的部分。

use std::collections::BTreeMap;

use zx_agent::ai::Usage;
use zx_agent::events::{RunOutcome, RunReport};
use zx_agent::transcript::ListedTranscript;

/// 一次模型请求后以 `outcome` 结束的运行的报告，没有文本、用量和错误。
pub(crate) fn report(outcome: RunOutcome) -> RunReport {
    RunReport {
        outcome,
        final_text: String::new(),
        model_requests: 1,
        retries: 0,
        usage: Usage::default(),
        tool_usage: BTreeMap::new(),
        denied_calls: 0,
        error: None,
        session_id: "session".into(),
    }
}

/// 列出的会话 `id`，其他都没有：没有目录、时间、消息和名字。
pub(crate) fn session(id: &str) -> ListedTranscript {
    ListedTranscript {
        id: id.into(),
        cwd: String::new(),
        started_ms: 0,
        last_activity_ms: 0,
        message_count: 0,
        first_prompt: None,
        name: None,
        labels: BTreeMap::new(),
    }
}
