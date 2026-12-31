//! 处理中断的运行留下的未完成工具调用。

use anyhow::{Context, Result};

use super::run_scope::{Origin, RunScope};
use super::{PERSIST_FAILED, Runner};
use crate::ai::{Message, ToolResultMessage};
use crate::events::{EventKind, Interruption};
use crate::time::now_ms;
use crate::tools::{Effects, Toolbox};
use crate::transcript::{StartRecord, Transcript};

impl RunScope<'_> {
    /// 为中断的运行留下的、没有结果的每个调用记录一个错误结果，
    /// 这样下一次请求不会暗示这样的调用什么都没做。调用永远不会再运行。
    /// 遇到第一个会话无法记录的结果时停止。
    pub(super) async fn recover_interrupted_calls(&mut self) -> Result<()> {
        for (result, recovered) in recovered_results(self.transcript, &self.config.tools) {
            self.append(result, Origin::default()).await?;
            // 记录之后才报告，所以事件从不声称有会话里没有的结果。
            self.trace.emit(recovered).await;
        }
        Ok(())
    }
}

impl Runner {
    /// 在空闲时、不发事件地记录运行开始时会记录的结果，因为没有运行读取它们：
    /// 在模型会读取的记录之前进行，否则那条记录会插在调用与其结果之间，让这些调用永远得不到回答。
    pub(crate) async fn recover_interrupted_calls(&mut self) -> Result<()> {
        for (result, _) in recovered_results(&self.transcript, &self.config.tools) {
            self.transcript.append_message(result).await.context(PERSIST_FAILED)?;
        }
        Ok(())
    }
}

/// 中断的运行留下的、没有结果的每个调用要记录的结果，按调用顺序，带着报告它的事件。
fn recovered_results(transcript: &Transcript, tools: &Toolbox) -> Vec<(Message, EventKind)> {
    transcript
        .interrupted_tool_calls()
        .into_iter()
        .map(|call| {
            let state = interruption(call.start, tools.effects(&call.tool_name));
            let recovered = EventKind::ToolCallRecovered {
                tool_call_id: call.tool_call_id.clone(),
                tool_name: call.tool_name.clone(),
                state,
            };
            let result = Message::ToolResult(ToolResultMessage {
                tool_call_id: call.tool_call_id,
                tool_name: call.tool_name,
                content: recovered_result(state).to_string(),
                images: Vec::new(),
                is_error: true,
                timestamp: now_ms(),
                duration_ms: None,
                details: None,
                usage: None,
            });
            (result, recovered)
        })
        .collect()
}

/// 恢复对一个被中断的调用能断言什么。有开始记录说明调用可能已经生效；没有开始记录，
/// 对只读工具（从不记录）或已不在配置中的工具（效果未知）说明不了什么。
fn interruption(start: StartRecord, effects: Option<Effects>) -> Interruption {
    match (start, effects) {
        (StartRecord::Present, _) => Interruption::Started,
        (StartRecord::NeverRun, _) | (StartRecord::Absent, Some(Effects::SideEffects)) => Interruption::NotStarted,
        (StartRecord::Absent, Some(Effects::ReadOnly)) => Interruption::ReadOnly,
        (StartRecord::Absent, None) => Interruption::StartUnknown,
    }
}

/// 模型看到的被中断调用的结果。
fn recovered_result(state: Interruption) -> &'static str {
    match state {
        Interruption::Started => {
            "Result unknown: this call started, but its result is not recorded here: the agent stopped before recording it, or the conversation went back to before it. It may have changed state; check the current state before running it again."
        }
        Interruption::StartUnknown => {
            "Result unknown: the agent stopped before this call's result was recorded, and whether the call started was not recorded. It may have changed state; check the current state before running it again."
        }
        Interruption::NotStarted => {
            "Not executed: the agent stopped before this call started, so it had no effect. Run it again if it is still needed."
        }
        Interruption::ReadOnly => {
            "No result: the agent stopped before this read-only call finished. It changed nothing; run it again if the result is still needed."
        }
    }
}
