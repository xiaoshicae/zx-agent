//! 把记录下来的续写片段拼成最终回答，并判断它是否被截断。

use crate::ai::{Message, StopReason, UserMessage, UserMessageKind};

/// `messages` 中的最后一个回答是否在输出 token 上限处被截断。
pub(super) fn is_truncated(messages: &[Message]) -> bool {
    messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(answer) => Some(answer),
            Message::System(_) | Message::User(_) | Message::ToolResult(_) => None,
        })
        .is_some_and(|answer| answer.stop_reason == StopReason::Length)
}

/// `messages` 中的最后一个回答，与它所续写的回答拼接：每个前面都有一条续写上一个回答的请求。
/// 中间的系统提示词更新被忽略。
pub(super) fn final_answer(messages: &[Message]) -> String {
    // 倒着走：先是最后一个回答，再是它之前的内容。
    let mut earlier = messages
        .iter()
        .rev()
        .filter(|message| !matches!(message, Message::System(_)));
    let mut answer = earlier.find_map(|message| match message {
        Message::Assistant(answer) => Some(answer),
        Message::System(_) | Message::User(_) | Message::ToolResult(_) => None,
    });
    let mut parts = Vec::new();
    while let Some(part) = answer {
        parts.push(part.text());
        answer = match (earlier.next(), earlier.next()) {
            (
                Some(Message::User(UserMessage {
                    kind: UserMessageKind::ContinueAnswer,
                    ..
                })),
                Some(Message::Assistant(previous)),
            ) => Some(previous),
            _ => None,
        };
    }
    parts.reverse();
    let mut joined = String::new();
    for part in &parts {
        // 模型常常重写被截断的那一行，而不是接着写。
        let repeated = overlap(&joined, part);
        joined.push_str(&part[repeated..]);
    }
    joined
}

/// 视为重复的最短重叠：更短的匹配只是巧合。
const MIN_OVERLAP_BYTES: usize = 8;
/// 查找的最长重叠，它限制了搜索范围。
const MAX_OVERLAP_BYTES: usize = 1000;

/// `next` 开头所含的 `previous` 末尾的最长部分的字节长度，
/// 在 [`MIN_OVERLAP_BYTES`] 到 [`MAX_OVERLAP_BYTES`] 之间；没有时为 0。
fn overlap(previous: &str, next: &str) -> usize {
    let longest = previous.len().min(next.len()).min(MAX_OVERLAP_BYTES);
    (MIN_OVERLAP_BYTES..=longest)
        .rev()
        .find(|&len| next.is_char_boundary(len) && previous.ends_with(&next[..len]))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{AssistantMessage, ContentBlock, SectionChange, StopReason, SystemMessage};

    #[test]
    fn a_final_answer_joins_marked_continuations_across_system_messages() {
        let answer = |text: &str| {
            let message = AssistantMessage::new(
                "p",
                "m",
                StopReason::Stop,
                vec![ContentBlock::Text { text: text.into() }],
            );
            Message::Assistant(message)
        };
        let update = Message::System(SystemMessage {
            sections: vec![SectionChange {
                name: "environment".into(),
                content: Some("changed".into()),
            }],
            timestamp: 0,
        });
        let messages = [
            Message::user("go"),
            answer("甲"),
            update,
            Message::continuation("continue"),
            answer("乙"),
        ];

        assert_eq!(final_answer(&messages), "甲乙");
    }

    #[test]
    fn short_overlaps_are_treated_as_coincidence() {
        assert_eq!(overlap("step 1", "1 more"), 0);
    }

    #[test]
    fn overlaps_are_measured_in_bytes_on_char_boundaries() {
        // "端口错误" 是 12 个字节，所以虽然只有 4 个字符，也算数。
        assert_eq!(overlap("数据库端口错误", "端口错误: 5433"), "端口错误".len());
    }
}
