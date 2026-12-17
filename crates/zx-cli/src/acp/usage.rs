//! 模型的上下文用了多少，以 `usage_update` 发送：回合中每个回答之后、回合结束时，
//! 以及会话打开或更换模型时。客户端对照上下文窗口显示它，所以 config.toml
//! 没有给出窗口的模型不发送。成本不发送：协议要求给出币种，而 config.toml 的价格没有写币种。

use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{SessionId, SessionUpdate, UsageUpdate};
use zx_agent::Session;
use zx_agent::ai::AssistantMessage;
use zx_agent::compaction;
use zx_util::stdio::eprint_line;

use super::models::Models;
use super::updates;

/// `answer` 之后的上下文：它收到的上下文与它写出的内容，按它的用量计算；运行进行中读不了会话。
/// 没有报告用量的回答（如失败的回答）什么也不计算。
pub(super) fn after_answer(
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    answer: &AssistantMessage,
    models: &Models,
) {
    if !answer.reports_usage() {
        return;
    }
    if let Some(size) = models.window(&answer.model) {
        send(cx, session_id, answer.usage.input_and_output(), size);
    }
}

/// `session` 下一次请求的上下文（客户端 `cx` 称该会话为 `session_id`）：上一个回答计算出的部分，
/// 加上对其后内容的估计。在会话空闲时读取；正在运行或已自行关闭的会话此刻不发送，
/// 由它的下一个回答或回合发送用量。
pub(super) fn of_session(cx: &ConnectionTo<Client>, session_id: &SessionId, session: &Session, models: &Models) {
    // 忙碌或已关闭：见上文。
    let Ok(model) = session.model() else {
        return;
    };
    let Some(size) = models.window(&model) else {
        return;
    };
    match session.with_transcript(compaction::context_tokens) {
        Ok(Ok(used)) => send(cx, session_id, used, size),
        // 读取模型之后变为忙碌或已关闭。
        Err(_) => {}
        // 只有无法序列化的消息会让估计失败；此时用量显示保持原样，原因写到 stderr。
        Ok(Err(error)) => eprint_line(&format!(
            "[acp] cannot estimate the context of session {}: {error:#}",
            session_id.0
        )),
    }
}

fn send(cx: &ConnectionTo<Client>, session_id: &SessionId, used: u64, size: u64) {
    updates::send(cx, session_id, SessionUpdate::UsageUpdate(UsageUpdate::new(used, size)));
}
