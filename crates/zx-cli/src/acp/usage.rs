//! 模型的上下文用了多少，以 `usage_update` 发送：回合中每个回答之后、回合结束时，
//! 以及会话打开或更换模型时。客户端对照上下文窗口显示它，所以 config.toml
//! 没有给出窗口的模型不发送。成本不发送：协议要求给出币种，而 config.toml 的价格没有写币种。

use std::collections::HashMap;

use agent_client_protocol::v1::schema::{SessionUpdate, UsageUpdate};
use zx_ai::{AssistantMessage, ModelMeta};
use zx_core::{Session, compaction};
use zx_util::stdio::eprint_line;

use super::updates::ClientSession;

/// `answer` 之后的上下文：它收到的上下文与它写出的内容，按它的用量计算；运行进行中读不了会话。
/// 没有报告用量的回答（如失败的回答）什么也不计算。
pub(super) fn after_answer(client: &ClientSession, answer: &AssistantMessage, models: &HashMap<String, ModelMeta>) {
    if !answer.reports_usage() {
        return;
    }
    if let Some(size) = window(models, &answer.model) {
        send(client, answer.usage.input_and_output(), size);
    }
}

/// `session`（客户端打开的 `client`）下一次请求的上下文：上一个回答计算出的部分，
/// 加上对其后内容的估计。在会话空闲时读取；正在运行或已自行关闭的会话此刻不发送，
/// 由它的下一个回答或回合发送用量。
pub(super) fn of_session(client: &ClientSession, session: &Session, models: &HashMap<String, ModelMeta>) {
    // 忙碌或已关闭：见上文。
    let Ok(model) = session.model() else {
        return;
    };
    let Some(size) = window(models, &model) else {
        return;
    };
    match session.with_transcript(compaction::context_tokens) {
        Ok(Ok(used)) => send(client, used, size),
        // 读取模型之后变为忙碌或已关闭。
        Err(_) => {}
        // 只有无法序列化的消息会让估计失败；此时用量显示保持原样，原因写到 stderr。
        Ok(Err(error)) => eprint_line(&format!(
            "[acp] cannot estimate the context of session {}: {error:#}",
            client.id.0
        )),
    }
}

/// `model` 的上下文窗口，单位 token；config.toml 没有给出时为 `None`。
fn window(models: &HashMap<String, ModelMeta>, model: &str) -> Option<u64> {
    models.get(model)?.context_window
}

fn send(client: &ClientSession, used: u64, size: u64) {
    client.send(SessionUpdate::UsageUpdate(UsageUpdate::new(used, size)));
}
