//! 经 Socket Mode 到达的内容（消息与按钮点击）、线程的历史，以及通道发出的转义后的文本与 block。

use serde_json::{Value, json};
use zx_core::events::ApprovalResult;

use super::{ALLOW_ACTION, DENY_ACTION, MAX_SECTION_CHARS};
use crate::platform::split_text;
use crate::{
    Addressee, ApprovalCard, ApprovalId, CardLabels, ChatId, ChatKind, Choice, Destination, ImageRef, Inbound,
    MessageId, Received, Said, SenderKind, ThreadId, UserId,
};

/// 作为图片转交的文件类型：模型 API 接受的那些。
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// `auth.test` 给出的机器人身份，用来区分它自己发的消息与其他人发的。
pub(super) struct Me {
    /// 它的用户 ID，@ 它时用的就是这个。
    pub(super) user: Option<String>,
    /// 它的 bot ID，它发的消息都带着，其中有些不带它的用户（“bot_message”：“it has no associated
    /// user”）。知道这个 ID 之后才会听到其他机器人。
    pub(super) bot: Option<String>,
}

impl Me {
    /// `message` 是否是别人说的话：不是编辑或加入，不是机器人自己发的；
    /// 另一个机器人的消息只在机器人能把它与自己的区分开时才算。
    fn hears(&self, message: &Value) -> bool {
        let mine = |own: &Option<String>, field: &str| own.is_some() && message[field].as_str() == own.as_deref();
        let own = mine(&self.user, "user") || mine(&self.bot, "bot_id");
        is_talk(message) && !own && (message.get("bot_id").is_none() || self.bot.is_some())
    }
}

/// 要转交的消息：私聊消息、@ 了机器人的频道消息，或频道线程中的回复。其他机器人在频道里发的与人发的
/// 一样转交，并标明是机器人发的：是否回答由服务决定。
///
/// 一次 @ 可能到达两次，分别作为 `app_mention` 和频道的 `message`；两者都是带有其频道与 `ts`
/// 的同一条消息，第二次到达时 backlog 能认出来。
pub(super) fn message(payload: &Value, me: &Me) -> Option<Inbound> {
    // Socket Mode 的负载“identical to the typical Events API payloads”，即事件外面有一层包装；
    // 但该页自己的示例给出的是不带包装的事件，所以两种都接受。
    let event = if payload["event"].is_object() {
        &payload["event"]
    } else {
        payload
    };
    let chat_kind = match (event["type"].as_str(), event["channel_type"].as_str()) {
        (Some("app_mention"), _) | (Some("message"), Some("channel" | "group")) => ChatKind::Group,
        (Some("message"), Some("im")) => ChatKind::Direct,
        _ => return None,
    };
    let sender_kind = if event.get("bot_id").is_some() {
        SenderKind::Bot
    } else {
        SenderKind::Person
    };
    // 私聊里的每条消息都是发给机器人的，所以私聊里不接收机器人发的消息。
    if !me.hears(event) || (sender_kind == SenderKind::Bot && chat_kind == ChatKind::Direct) {
        return None;
    }
    let sender = speaker(event)?;
    let channel = event["channel"].as_str()?;
    let ts = event["ts"].as_str()?;
    // 没有文本的消息对模型没有内容：不转交，与没有发送者的消息一样。
    let raw = text_of(event)?;
    let bot = me.user.as_deref();
    let thread = event["thread_ts"].as_str().map(|ts| ThreadId(ts.into()));
    let addressee = match (chat_kind, event["type"].as_str()) {
        (ChatKind::Direct, _) | (ChatKind::Group, Some("app_mention")) => Addressee::Bot,
        (ChatKind::Group, _) => addressee(&raw, bot),
    };
    // 频道里直接说的话与机器人无关，除非 @ 了它。
    if chat_kind == ChatKind::Group && thread.is_none() && addressee != Addressee::Bot {
        return None;
    }
    Some(Inbound::Message(Received {
        id: MessageId(ts.into()),
        at: Destination {
            chat: ChatId(channel.into()),
            thread,
        },
        chat_kind,
        addressee,
        sender: UserId(sender.into()),
        sender_kind,
        text: unescape(&without_mention(&raw, bot)),
        images: images(event),
    }))
}

/// `message` 附带的图片：其中模型 API 接受的类型的文件，以私有 URL 表示，访问需要 bot token。Slack
/// 没有给出 URL 的文件（例如刚分享进 Slack Connect 频道的文件）不包括在内。
fn images(message: &Value) -> Vec<ImageRef> {
    let Some(files) = message["files"].as_array() else {
        return Vec::new();
    };
    files
        .iter()
        .filter(|file| IMAGE_TYPES.contains(&file["mimetype"].as_str().unwrap_or_default()))
        .filter_map(|file| {
            let url = file["url_private_download"]
                .as_str()
                .or_else(|| file["url_private"].as_str())?;
            let name = file["name"]
                .as_str()
                .or_else(|| file["title"].as_str())
                .unwrap_or("image");
            Some(ImageRef {
                key: url.into(),
                name: name.into(),
            })
        })
        .collect()
}

/// `message` 的发送者：它的用户；集成没有用户，用其 bot ID。
fn speaker(message: &Value) -> Option<&str> {
    message["user"].as_str().or_else(|| message["bot_id"].as_str())
}

/// `message` 说了什么：它的文本；没有文本时用其附件的内容，集成把内容放在附件里。没有 text 字段时为
/// `None`。
fn text_of(message: &Value) -> Option<String> {
    let text = message["text"].as_str()?;
    let attached = if text.trim().is_empty() {
        attached_text(message)
    } else {
        None
    };
    Some(attached.unwrap_or_else(|| text.to_string()))
}

/// `message` 的附件说了什么，每个附件一行：取附件的 `pretext`、`title` 与 `text`，没有这些时取
/// `fallback`，即“plain text summary of the attachment”。附件什么也没说时为 `None`。
fn attached_text(message: &Value) -> Option<String> {
    fn said(value: &Value) -> Option<&str> {
        value.as_str().map(str::trim).filter(|text| !text.is_empty())
    }
    let mut lines = Vec::new();
    for attachment in message["attachments"].as_array()? {
        let before = lines.len();
        lines.extend(
            ["pretext", "title", "text"]
                .iter()
                .filter_map(|key| said(&attachment[*key])),
        );
        if lines.len() == before {
            lines.extend(said(&attachment["fallback"]));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// 按其中 @ 用户的标记（`<@U…>`）判断频道消息是发给谁的。
fn addressee(text: &str, bot: Option<&str>) -> Addressee {
    if bot.is_some_and(|bot| text.contains(&format!("<@{bot}>"))) {
        Addressee::Bot
    } else if text.contains("<@") {
        Addressee::Others
    } else {
        Addressee::Nobody
    }
}

/// `conversations.replies` 或 `conversations.history` 回应中说过的话，按回应中的顺序，
/// 包括其他机器人的消息：剔除机器人自己发的消息、编辑与加入，以及没有发送者或文本的消息。
pub(super) fn history(answer: &Value, me: &Me) -> Vec<Said> {
    let Some(messages) = answer["messages"].as_array() else {
        return Vec::new();
    };
    messages
        .iter()
        .filter(|message| me.hears(message))
        .filter_map(|message| {
            let raw = text_of(message)?;
            // 机器人的消息无论 @ 了谁，都不算发给本机器人（[`Said::addressee`]）。
            let addressee = if message.get("bot_id").is_some() {
                Addressee::Others
            } else {
                addressee(&raw, me.user.as_deref())
            };
            Some(Said {
                id: MessageId(message["ts"].as_str()?.into()),
                sender: UserId(speaker(message)?.into()),
                text: unescape(raw.trim()),
                addressee,
            })
        })
        .collect()
}

/// `block_actions` 负载中对卡片按钮的点击。
pub(super) fn decisions(payload: &Value) -> Vec<Inbound> {
    if payload["type"] != "block_actions" {
        return Vec::new();
    }
    let (Some(user), Some(channel)) = (
        payload["user"]["id"].as_str(),
        payload["channel"]["id"]
            .as_str()
            .or_else(|| payload["container"]["channel_id"].as_str()),
    ) else {
        return Vec::new();
    };
    // 较早的卡片或其他发送者可能没有在 value 里放线程。
    let fallback = payload["message"]["thread_ts"]
        .as_str()
        .or_else(|| payload["container"]["thread_ts"].as_str());
    // 没有 action 的负载没有什么要决定的。
    let actions = payload["actions"].as_array().map(Vec::as_slice).unwrap_or_default();
    actions
        .iter()
        .filter_map(|action| {
            let choice = match action["action_id"].as_str()? {
                ALLOW_ACTION => Choice::AllowOnce,
                DENY_ACTION => Choice::Deny,
                _ => return None,
            };
            let value = action["value"].as_str()?;
            let (thread, approval) = match value.split_once('/') {
                Some((thread, approval)) => (Some(thread), approval),
                None => (fallback, value),
            };
            Some(Inbound::Decision {
                at: Destination {
                    chat: ChatId(channel.into()),
                    thread: thread.map(|ts| ThreadId(ts.into())),
                },
                user: UserId(user.into()),
                approval: ApprovalId(approval.into()),
                choice,
            })
        })
        .collect()
}

/// 去掉了 @ 机器人的文本。
fn without_mention(text: &str, bot: Option<&str>) -> String {
    match bot {
        Some(bot) => text.replace(&format!("<@{bot}>"), "").trim().to_string(),
        None => text.trim().to_string(),
    }
}

/// Slack 在消息文本中把 `&`、`<` 与 `>` 写成实体。
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// 把 `&`、`<` 与 `>` 写成实体，使文本永远不会被当作 @ 或链接。
pub(super) fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        push_escaped(&mut escaped, c);
    }
    escaped
}

/// 把 `c` 写成消息文本：`&`、`<` 与 `>` 写成实体。
fn push_escaped(out: &mut String, c: char) {
    match c {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        c => out.push(c),
    }
}

/// 把转义后的文本拆成每段最多 `max` 个字符，从不在实体中间切开：第一段与其余各段。
pub(super) fn split(text: &str, max: usize) -> (String, Vec<String>) {
    split_text(text, max, push_escaped)
}

/// 卡片在打开时与关闭后显示的请求 `card` 的内容：已转义，不超过 section block 的长度。
pub(super) fn card_request(labels: &CardLabels, card: &ApprovalCard) -> String {
    let head = format!("*{}*: `{}`\n```", escape(&labels.title), escape(&card.tool));
    let tail = format!("```\n{}: {}", escape(&labels.reason), escape(&card.reason));
    let room = MAX_SECTION_CHARS.saturating_sub(head.chars().count() + tail.chars().count() + 1);
    let (mut summary, rest) = split(&card.summary, room);
    // 下一个实体放不下时，这一段在用满空间之前就结束，所以请求是否被截断要看剩下的段，
    // 而不是这一段的长度。
    if !rest.is_empty() {
        summary.push('…');
    }
    format!("{head}{summary}{tail}")
}

pub(super) fn section(text: &str) -> Value {
    json!({"type": "section", "text": {"type": "mrkdwn", "text": text}})
}

pub(super) fn button(label: &str, action: &str, value: &str, style: &str) -> Value {
    json!({
        "type": "button",
        "text": {"type": "plain_text", "text": label},
        "action_id": action,
        "value": value,
        "style": style,
    })
}

/// 已关闭卡片的结果行，已转义：发生了什么，以及 @ 决定人。
pub(super) fn resolution(labels: &CardLabels, user: Option<&UserId>, result: ApprovalResult) -> String {
    let what = labels.outcome(result);
    // @ 是标记，保持原样；只有标签是文本。
    match user {
        Some(user) => format!("{} (<@{user}>)", escape(what)),
        None => escape(what),
    }
}

/// `message` 是否是某人说的话：编辑、删除与加入带有 subtype，但同时发到频道的线程回复带
/// `thread_broadcast`，集成发的消息带 `bot_message`，带文件的消息带 `file_share`，
/// 这些与其他消息一样都算说的话。
fn is_talk(message: &Value) -> bool {
    match message.get("subtype") {
        None => true,
        Some(subtype) => ["thread_broadcast", "bot_message", "file_share"]
            .iter()
            .any(|said| subtype == said),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 为 `summary` 的 bash 调用生成的卡片，策略询问的原因是 `why`。
    fn bash(summary: &str) -> ApprovalCard {
        ApprovalCard {
            tool: "bash".into(),
            summary: summary.into(),
            reason: "why".into(),
        }
    }

    /// 拆分后的各段，按顺序排列。
    fn parts((first, rest): (String, Vec<String>)) -> Vec<String> {
        let mut parts = vec![first];
        parts.extend(rest);
        parts
    }

    #[test]
    fn text_is_escaped_and_split_without_breaking_an_entity() {
        assert_eq!(escape("a < b && c > d"), "a &lt; b &amp;&amp; c &gt; d");
        assert_eq!(parts(split("ab<cd", 4)), ["ab", "&lt;", "cd"]);
        assert_eq!(split("", 10), (String::new(), Vec::new()));
    }

    #[test]
    fn a_split_prefers_the_last_line_break_of_the_part() {
        assert_eq!(parts(split("aaaa\nbbbb", 7)), ["aaaa\n", "bbbb"]);
        // 在前一半里换行会让一段太短；硬切。
        assert_eq!(parts(split("a\nbbbbbbb", 6)), ["a\nbbbb", "bbb"]);
    }

    #[test]
    fn a_split_counts_characters_not_bytes() {
        assert_eq!(parts(split("界界界", 2)), ["界界", "界"]);
    }

    #[test]
    fn incoming_entities_are_restored() {
        assert_eq!(unescape("a &lt; b &amp;&amp; c &gt; d"), "a < b && c > d");
    }

    #[test]
    fn the_bot_mention_is_removed() {
        assert_eq!(without_mention("<@UBOT> check <@U2>", Some("UBOT")), "check <@U2>");
    }

    #[test]
    fn a_cut_request_ends_with_an_ellipsis_when_an_entity_ends_its_part_early() {
        // 这里留给请求的空间（2974）不是 `&lt;` 的四个字符的整数倍，
        // 所以放得下的那一段比空间少两个字符就结束了。
        let labels = CardLabels {
            title: "T".into(),
            reason: "R".into(),
            ..CardLabels::default()
        };
        let request = card_request(&labels, &bash(&"<".repeat(5000)));
        assert!(request.chars().count() <= MAX_SECTION_CHARS);
        assert!(request.contains("&lt;…```"), "{request}");
        assert!(!card_request(&labels, &bash("ls -l")).contains('…'));
    }

    #[test]
    fn a_long_request_fits_in_a_section() {
        let request = card_request(&CardLabels::default(), &bash(&"<".repeat(5000)));
        assert!(
            request.chars().count() <= MAX_SECTION_CHARS,
            "{}",
            request.chars().count()
        );
        assert!(request.contains("…"));
    }
}
