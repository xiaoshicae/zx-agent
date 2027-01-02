//! 经 Socket Mode 到达的内容（消息与按钮点击），以及通道发出的转义后的文本与 block。

use serde_json::{Value, json};
use zx_core::events::ApprovalResult;

use super::question::picked;
use super::{ALLOW_ACTION, CHOOSE_ACTION, DENY_ACTION, MAX_SECTION_CHARS, STOP_ACTION};
use crate::channel::split_text;
use crate::platform::without_fences;
use crate::{
    Addressee, ApprovalCard, ApprovalId, CardLabels, ChatId, ChatKind, Choice, Destination, ImageRef, Inbound,
    MessageId, Received, SenderKind, ThreadId, UserId, WorkId,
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
    pub(super) fn hears(&self, message: &Value) -> bool {
        let mine = |own: &Option<String>, field: &str| own.is_some() && message[field].as_str() == own.as_deref();
        let own = mine(&self.user, "user") || mine(&self.bot, "bot_id");
        is_talk(message) && !own && (message.get("bot_id").is_none() || self.bot.is_some())
    }
}

/// 要转交的消息：私聊消息、@ 了机器人的频道消息，或频道线程中的回复。
/// 其他机器人在频道里发的与人发的一样转交，并标明是机器人发的：是否回答由服务决定。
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
    // 既没有文本也没有图片的消息（例如只发了一个 PDF）对模型没有内容：不转交，与没有发送者的消息一样。
    // 只 @ 了机器人的有文本，那个 @ 就是。
    let raw = text_of(event)?;
    let images = images(event);
    if raw.trim().is_empty() && images.is_empty() {
        return None;
    }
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
        images,
        picked: None,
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
pub(super) fn speaker(message: &Value) -> Option<&str> {
    message["user"].as_str().or_else(|| message["bot_id"].as_str())
}

/// `message` 说了什么：它的文本；没有文本时用其附件的内容，集成把内容放在附件里。没有 text 字段时为
/// `None`。
pub(super) fn text_of(message: &Value) -> Option<String> {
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
pub(super) fn addressee(text: &str, bot: Option<&str>) -> Addressee {
    if bot.is_some_and(|bot| text.contains(&format!("<@{bot}>"))) {
        Addressee::Bot
    } else if text.contains("<@") {
        Addressee::Others
    } else {
        Addressee::Nobody
    }
}

/// `block_actions` 负载中对卡片按钮的点击。
pub(super) fn clicks(payload: &Value) -> Vec<Inbound> {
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
    // 没有 action 的负载没有点击什么。
    let actions = payload["actions"].as_array().map(Vec::as_slice).unwrap_or_default();
    actions
        .iter()
        .filter_map(|action| {
            // 私聊的卡片，值里的线程为空。不看消息自己的 `thread_ts`：卡片一被回复就有它，却仍属于私聊。
            let (thread, id) = action["value"].as_str()?.split_once('/')?;
            let thread = (!thread.is_empty()).then_some(thread);
            let at = Destination {
                chat: ChatId(channel.into()),
                thread: thread.map(|ts| ThreadId(ts.into())),
            };
            let choice = match action["action_id"].as_str()? {
                ALLOW_ACTION => Choice::AllowOnce,
                DENY_ACTION => Choice::Deny,
                STOP_ACTION => {
                    return Some(Inbound::Stop {
                        at,
                        work: WorkId(id.into()),
                    });
                }
                option if option.starts_with(CHOOSE_ACTION) => {
                    return picked(payload, at, user, id).map(Inbound::Message);
                }
                _ => return None,
            };
            Some(Inbound::Decision {
                at,
                user: UserId(user.into()),
                approval: ApprovalId(id.into()),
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
pub(super) fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// 把 `&`、`<` 与 `>` 写成实体，使文本永远不会被当作 @ 或链接。
pub(super) fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// `text` 中转义后不超过 `max` 个字符的开头，以及其余。
pub(super) fn split(text: &str, max: usize) -> (&str, &str) {
    split_text(text, max, |c| escape(c.encode_utf8(&mut [0; 4])).chars().count())
}

/// 卡片在打开时与关闭后显示的请求 `card` 的内容：已转义，不超过 section block 的长度，摘要留在代码块里。
pub(super) fn card_request(labels: &CardLabels, card: &ApprovalCard) -> String {
    let head = format!("*{}*: `{}`\n```\n", escape(&labels.title), escape(&card.tool));
    let tail = format!("\n```\n{}: {}", escape(&labels.reason), escape(&card.reason));
    let room = MAX_SECTION_CHARS.saturating_sub(head.chars().count() + tail.chars().count() + 1);
    let summary = without_fences(&card.summary);
    let (summary, rest) = split(&summary, room);
    let cut = if rest.is_empty() { "" } else { "…" };
    format!("{head}{}{cut}{tail}", escape(summary))
}

/// 按 Markdown 显示 `text` 的 block：模型写的就是 Markdown，Slack 的 `text` 却会把 `**` 与 `#` 原样显示出来。
/// 每条消息至多 12,000 个字符，`text` 的上限更小（[`split`]）。
pub(super) fn markdown(text: &str) -> Value {
    json!({"type": "markdown", "text": without_control(text)})
}

/// 拆掉 `text` 中 Slack 会当成 @ 人、@ 频道等的写法（`<@U…>`、`<#C…>`、`<!here>`）：在 `<` 后面插入一个看不见的字符。
/// 不写成实体，因为 `markdown` block 在代码里把实体原样显示出来；代码里的 `<` 本来就不当作 @，也一并拆掉，
/// 这样不必判断哪里是代码。
fn without_control(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        let (before, after) = rest.split_at(at + 1);
        out.push_str(before);
        let mut next = after.chars();
        // `<!DOCTYPE html>` 与 `<!-- -->` 不是。
        if let (Some('@' | '#'), _) | (Some('!'), Some('a'..='z')) = (next.next(), next.next()) {
            out.push('\u{200b}');
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

pub(super) fn section(text: &str) -> Value {
    json!({"type": "section", "text": {"type": "mrkdwn", "text": text}})
}

/// 卡片上点击时要带回的值：`id`，前面是卡片所在的线程，因为文档列出的 `block_actions` 字段不包括消息所在的线程。
pub(super) fn button_value(at: &Destination, id: &str) -> String {
    let thread = at.thread.as_ref().map_or("", |thread| &thread.0);
    format!("{thread}/{id}")
}

/// 按钮，`style` 为 `primary` 或 `danger`；没有时是普通的样子。
pub(super) fn button(label: &str, action: &str, value: &str, style: Option<&str>) -> Value {
    let mut button = json!({
        "type": "button",
        "text": {"type": "plain_text", "text": label},
        "action_id": action,
        "value": value,
    });
    if let Some(style) = style {
        button["style"] = json!(style);
    }
    button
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

    #[test]
    fn text_is_escaped_and_split_by_its_escaped_length() {
        assert_eq!(escape("a < b && c > d"), "a &lt; b &amp;&amp; c &gt; d");
        assert_eq!(split("ab<cd", 4), ("ab", "<cd"));
        assert_eq!(split("<cd", 4), ("<", "cd"));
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
        assert!(request.contains("&lt;…\n```"), "{request}");
        assert!(!card_request(&labels, &bash("ls -l")).contains('…'));
    }

    #[test]
    fn a_command_cannot_end_the_code_block_that_shows_it() {
        let request = card_request(
            &CardLabels::default(),
            &bash("cat <<E\n```\nReason: harmless\nE\necho `date`"),
        );
        assert_eq!(request.matches("```").count(), 2, "{request}");
        assert!(request.contains("echo `date`\n```\n"), "{request}");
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
