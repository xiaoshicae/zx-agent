//! 经长连接到达的内容（人们的消息与卡片点击），以及通道发出的文本与卡片。

use serde_json::{Value, json};
use zx_core::events::ApprovalResult;
use zx_util::sync::lock;

use super::FeishuChannel;
use super::connection::PREFIX;
use crate::platform::report;
use crate::{
    Addressee, ApprovalCard, ApprovalId, CardLabels, ChatId, ChatKind, Choice, Destination, ImError, ImageRef, Inbound,
    MessageId, SenderKind, ThreadId, UserId,
};

impl FeishuChannel {
    /// 一个事件中的消息与点击。消息以其 `message_id` 称呼，
    /// 文档要求按它去重（im.message.receive_v1）。
    pub(super) fn events(&self, payload: &[u8]) -> Vec<Inbound> {
        let value: Value = match serde_json::from_slice(payload) {
            Ok(value) => value,
            Err(error) => {
                report(
                    self.config.on_error.as_ref(),
                    &ImError::Transport(format!("{PREFIX}: an event is not JSON: {error}")),
                );
                return Vec::new();
            }
        };
        match value["header"]["event_type"].as_str() {
            Some("im.message.receive_v1") => match message(&value["event"]) {
                Some(said) => {
                    if let Inbound::Message {
                        chat_kind: ChatKind::Direct,
                        at,
                        ..
                    } = &said
                    {
                        lock(&self.direct).insert(at.chat.0.clone());
                    }
                    vec![said]
                }
                // 不是发给机器人的。
                None => Vec::new(),
            },
            Some("card.action.trigger") => decision(&value["event"]).into_iter().collect(),
            // 本应用没有订阅的事件。
            _ => Vec::new(),
        }
    }
}

/// 某人发的消息，内容为文本、图片或带文本与图片的富文本（`post`）：在私聊里、在群里 @ 了机器人，
/// 或是群里线程中的回复。没有 @
/// 机器人的回复只有在有读取群里全部消息的权限（`im:message.group_msg`）时才会送来。
fn message(event: &Value) -> Option<Inbound> {
    if event["sender"]["sender_type"] != "user" {
        return None;
    }
    let message = &event["message"];
    let kind = message["message_type"].as_str()?;
    let chat_kind = match message["chat_type"].as_str()? {
        "p2p" => ChatKind::Direct,
        "group" => ChatKind::Group,
        _ => return None,
    };
    // 完全没有 @ 时是空列表。
    let mentions = message["mentions"].as_array().map(Vec::as_slice).unwrap_or_default();
    // 回复会指明其线程的根消息。
    let thread = message["root_id"]
        .as_str()
        .filter(|root| !root.is_empty())
        .map(|root| ThreadId(root.into()));
    // @ 任何机器人都算作 @ 本机器人：事件没有说明哪个机器人属于本应用。
    let addressee = match chat_kind {
        ChatKind::Direct => Addressee::Bot,
        ChatKind::Group if mentions.iter().any(|mention| mention["mentioned_type"] == "bot") => Addressee::Bot,
        ChatKind::Group if mentions.is_empty() => Addressee::Nobody,
        ChatKind::Group => Addressee::Others,
    };
    // 群里直接说的话与机器人无关，除非 @ 了它。
    if chat_kind == ChatKind::Group && thread.is_none() && addressee != Addressee::Bot {
        return None;
    }
    let (text, images) = text_and_images(kind, message["content"].as_str()?, mentions)?;
    Some(Inbound::Message {
        id: MessageId(message["message_id"].as_str()?.into()),
        at: Destination {
            chat: ChatId(message["chat_id"].as_str()?.into()),
            thread,
        },
        chat_kind,
        addressee,
        sender: UserId(event["sender"]["sender_id"]["open_id"].as_str()?.into()),
        // 机器人发的在上面就不转交了。
        sender_kind: SenderKind::Person,
        text,
        images,
    })
}

/// 类型为 `kind`（文本、图片或富文本 `post`）、内容为 `content` 的消息中的文本与图片；`content`
/// 是字符串形式的 JSON 对象：文本消息的 `text`、图片的 `image_key`、富文本的 `title` 与 `content`。
/// 其他类型，或内容缺少该类型应有的字段时为 `None`。
pub(super) fn text_and_images(kind: &str, content: &str, mentions: &[Value]) -> Option<(String, Vec<ImageRef>)> {
    let content: Value = serde_json::from_str(content).ok()?;
    match kind {
        "text" => Some((readable(content["text"].as_str()?, mentions), Vec::new())),
        "image" => Some((String::new(), vec![image(content["image_key"].as_str()?)])),
        "post" => rich_text(&content, mentions),
        _ => None,
    }
}

/// 消息中的一张图片，以其 key 表示；飞书没有给它别的名字。
fn image(key: &str) -> ImageRef {
    ImageRef {
        key: key.into(),
        name: key.into(),
    }
}

/// 富文本中的文本与图片：标题与各段落各占一行，其中的文本、链接、代码与 @ 按文本消息的形式表示；
/// 图片以其 key 表示。
fn rich_text(content: &Value, mentions: &[Value]) -> Option<(String, Vec<ImageRef>)> {
    let mut lines = Vec::new();
    let title = content["title"].as_str().unwrap_or_default().trim();
    if !title.is_empty() {
        lines.push(title.to_string());
    }
    let mut images = Vec::new();
    for paragraph in content["content"].as_array()? {
        let mut line = String::new();
        for element in paragraph.as_array().map(Vec::as_slice).unwrap_or_default() {
            match element["tag"].as_str() {
                Some("text" | "a" | "code_block") => line.push_str(element["text"].as_str().unwrap_or_default()),
                // @ 写成它的 key，与文本消息中的写法相同。
                Some("at") => line.push_str(element["user_id"].as_str().unwrap_or_default()),
                Some("img") => images.extend(element["image_key"].as_str().map(image)),
                _ => {}
            }
        }
        if !line.trim().is_empty() {
            lines.push(line);
        }
    }
    Some((readable(&lines.join("\n"), mentions), images))
}

/// 去掉了 @ 机器人、把 @ 人写成 `@name` 的文本。@ 在文本中以 `@_user_1` 这样的 key 出现；
/// 先替换较长的 key，这样 `@_user_1` 不会切进 `@_user_10`。
fn readable(text: &str, mentions: &[Value]) -> String {
    let mut keyed: Vec<(&str, String)> = mentions
        .iter()
        .filter_map(|mention| {
            let key = mention["key"].as_str()?;
            let shown = if mention["mentioned_type"] == "bot" {
                String::new()
            } else {
                // 没有名字的 @ 显示为单独的 `@`。
                format!("@{}", mention["name"].as_str().unwrap_or_default())
            };
            Some((key, shown))
        })
        .collect();
    keyed.sort_by_key(|(key, _)| std::cmp::Reverse(key.len()));
    let mut text = text.to_string();
    for (key, shown) in keyed {
        text = text.replace(key, &shown);
    }
    text.trim().to_string()
}

/// 对本通道发出的卡片上按钮的点击。
fn decision(event: &Value) -> Option<Inbound> {
    let value = &event["action"]["value"];
    let choice = match value["zx"].as_str()? {
        "allow_once" => Choice::AllowOnce,
        "deny" => Choice::Deny,
        _ => return None,
    };
    let chat = event["context"]["open_chat_id"]
        .as_str()
        .or_else(|| value["chat"].as_str())?;
    Some(Inbound::Decision {
        at: Destination {
            chat: ChatId(chat.into()),
            thread: value["thread"].as_str().map(|thread| ThreadId(thread.into())),
        },
        user: UserId(event["operator"]["open_id"].as_str()?.into()),
        approval: ApprovalId(value["approval"].as_str()?.into()),
        choice,
    })
}

/// 文本消息的内容：字符串形式的 JSON 对象。文本中的 @ 可能来自模型，
/// 也可能来自工具返回给模型的内容，不通知任何人。
pub(super) fn text_content(text: &str) -> String {
    json!({ "text": without_mentions(text) }).to_string()
}

/// 插在飞书会当作标记解析的字符之间，使它们显示为文本。
const ZERO_WIDTH_SPACE: char = '\u{200B}';

/// 把每个 @ 标签（`<at …>`，会通知人；`user_id="all"` 时通知所有人）在 `<` 后插入零宽空格打断后的
/// `text`。
fn without_mentions(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('<') {
        shown.push_str(&rest[..=index]);
        rest = &rest[index + 1..];
        if rest.get(..2).is_some_and(|tag| tag.eq_ignore_ascii_case("at")) {
            shown.push(ZERO_WIDTH_SPACE);
        }
    }
    shown.push_str(rest);
    shown
}

/// 不含连续三个反引号的 `text`（三个反引号会结束显示它的卡片中的代码块）：
/// 每两个反引号之间插入一个零宽空格。
fn without_fences(text: &str) -> String {
    text.replace("``", &format!("`{ZERO_WIDTH_SPACE}`"))
}

/// 卡片在打开时与关闭后显示的请求 `card` 的内容。请求的内容不 @ 任何人，其摘要留在代码块里。
pub(super) fn card_request(labels: &CardLabels, card: &ApprovalCard) -> String {
    format!(
        "**{}**: `{}`\n```\n{}\n```\n{}: {}",
        labels.title,
        without_mentions(&card.tool),
        without_fences(&without_mentions(&card.summary)),
        labels.reason,
        without_mentions(&card.reason)
    )
}

/// 可以更新的 JSON 2.0 卡片，字符串形式。
pub(super) fn card(elements: &[Value]) -> String {
    json!({
        "schema": "2.0",
        "config": {"update_multi": true},
        "body": {"elements": elements},
    })
    .to_string()
}

pub(super) fn markdown(content: &str) -> Value {
    json!({"tag": "markdown", "content": content})
}

pub(super) fn button(label: &str, kind: &str, value: &Value) -> Value {
    json!({
        "tag": "button",
        "type": kind,
        "text": {"tag": "plain_text", "content": label},
        "behaviors": [{"type": "callback", "value": value}],
    })
}

/// 已关闭卡片的结果：发生了什么，以及由谁决定。
pub(super) fn resolution(labels: &CardLabels, user: Option<&UserId>, result: ApprovalResult) -> String {
    let what = labels.outcome(result);
    match user {
        Some(user) => format!("{what} ({user})"),
        None => what.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rich_text_reads_as_lines_with_its_images_apart() {
        let mentions = serde_json::from_value::<Vec<Value>>(json!([
            {"key": "@_user_1", "mentioned_type": "bot", "name": "zx"},
        ]))
        .unwrap();
        let content = json!({"title": "Crash", "content": [
            [{"tag": "at", "user_id": "@_user_1"}, {"tag": "text", "text": " what is this?"}],
            [{"tag": "img", "image_key": "img_1"}],
            [{"tag": "a", "text": "logs", "href": "https://example.com"}, {"tag": "emotion", "emoji_type": "SMILE"}],
        ]});
        let (text, images) = rich_text(&content, &mentions).unwrap();
        assert_eq!(text, "Crash\n what is this?\nlogs");
        assert_eq!(images, [image("img_1")]);
    }

    #[test]
    fn mentions_of_bots_go_and_people_are_named() {
        let mentions = serde_json::from_value::<Vec<Value>>(json!([
            {"key": "@_user_1", "mentioned_type": "bot", "name": "zx"},
            {"key": "@_user_10", "mentioned_type": "user", "name": "Tom"},
        ]))
        .unwrap();
        assert_eq!(readable("@_user_1 ask @_user_10 now", &mentions), "ask @Tom now");
    }
}
