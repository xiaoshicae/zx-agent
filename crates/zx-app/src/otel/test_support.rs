//! 信号与 span 的测试共用的部分。

use zx_agent::events::{EVENT_SCHEMA_VERSION, Event, EventKind};

/// 测试事件所属的运行。
pub(super) const RUN: &str = "6f1c2c4e-0000-4000-8000-000000000001";

/// 运行 `RUN` 在 `at_ms` 时的一个事件，位于会话 `s1` 中。
pub(super) fn event(at_ms: u64, event: EventKind) -> Event {
    Event {
        schema_version: EVENT_SCHEMA_VERSION,
        seq: at_ms,
        at_ms,
        session_id: "s1".into(),
        run_id: RUN.into(),
        event,
    }
}
