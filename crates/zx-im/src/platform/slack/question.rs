//! 提问卡片在 Slack 里的样子：问题下面每个选项一个按钮；点选之后按钮换成谁选了什么。

use serde_json::{Value, json};

use super::CHOOSE_ACTION;
use super::events::{button, button_value, escape, markdown, section, unescape};
use crate::{Addressee, ChatKind, Destination, MessageId, Picked, Received, SenderKind, UserId};

/// 在 `to` 问 `question` 的卡片的各个 block。
pub(super) fn blocks(to: &Destination, question: &str, options: &[String]) -> Value {
    let option = |(at, option): (usize, &String)| {
        // 同一个 block 里的 `action_id` 不能相同。
        button(option, &format!("{CHOOSE_ACTION}{at}"), &button_value(to, option), None)
    };
    let buttons: Vec<Value> = options.iter().enumerate().map(option).collect();
    json!([markdown(question), {"type": "actions", "elements": buttons}])
}

/// `block_actions` 的负载 `payload` 中，`user` 在 `at` 的提问卡片上点了 `option`：当作他说了这句话。
pub(super) fn picked(payload: &Value, at: Destination, user: &str, option: &str) -> Option<Received> {
    let card = &payload["message"];
    Some(Received {
        id: MessageId(card["ts"].as_str()?.into()),
        chat_kind: if at.thread.is_some() {
            ChatKind::Group
        } else {
            ChatKind::Direct
        },
        at,
        addressee: Addressee::Bot,
        sender: UserId(user.into()),
        sender_kind: SenderKind::Person,
        text: option.into(),
        images: Vec::new(),
        picked: Some(Picked {
            question: unescape(card["text"].as_str().unwrap_or_default()),
            card: card["blocks"].clone(),
        }),
    })
}

/// `user` 在 `card` 上选了 `option` 之后的各个 block。问题沿用 Slack 送回的样子：送回的文本丢了换行，不能用它重写。
pub(super) fn settled(card: &Value, user: &UserId, option: &str) -> Value {
    let card = card.as_array().map(Vec::as_slice).unwrap_or_default();
    let question = card.iter().filter(|block| block["type"] != "actions").cloned();
    let chosen = section(&format!("✅ {} (<@{user}>)", escape(option)));
    question.chain([chosen]).collect()
}
