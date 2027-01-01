//! 对话中机器人第一次回答之前说过的话，经 Web API 读取：一个线程，或频道里自上次 @ 机器人以来的消息。
//! 需要 `channels:history` 或 `groups:history`。

use serde_json::Value;

use super::SlackChannel;
use super::events::{Me, addressee, speaker, text_of, unescape};
use crate::platform::rate_limit::RATE_LIMIT_RETRIES;
use crate::{Addressee, Destination, ImError, MessageId, MessageRef, Said, ThreadId, UserId};

/// 一次 `conversations.replies` 或 `conversations.history` 调用请求的消息数：Slack
/// 建议的最大值（两个方法的 “Pagination”：“We recommend no more than 200 results at a time”）。
const PAGE_MESSAGES: &str = "200";
/// 一个线程最多从开头读取的页数：与 Slack 不分页时返回的线程消息数相当（conversations.replies，
/// “Pagination by time”：“up to 1000 messages”）。
const MAX_PAGES: usize = 5;

impl SlackChannel {
    /// 线程 `thread` 在 `mention` 之前说过的话，从旧到新，最多是最新的 `limit` 条：逐页读
    /// `conversations.replies`，Slack 按从旧到新返回线程的根消息与回复（“The earliest messages in the
    /// time range are returned first”），所以最新的在最后一页。
    ///
    /// 只有第一页失败才让调用失败。之后某一页读不出，或线程超过 [`MAX_PAGES`] 页时，
    /// 以到那时读到的最新消息结束读取，并报告。
    pub(super) async fn thread_history(
        &self,
        mention: &MessageRef,
        thread: &ThreadId,
        limit: usize,
    ) -> Result<Vec<Said>, ImError> {
        let me = self.me().await?;
        let mut latest = Vec::new();
        let mut cursor = String::new();
        for page in 0..MAX_PAGES {
            // 之后的页立即放弃：等过它的限频可能比调用方等得还久，已读到的页也会随之丢失。
            let retries = if page == 0 { RATE_LIMIT_RETRIES } else { 0 };
            let answer = match self.replies_page(mention, thread, &cursor, retries).await {
                Ok(answer) => answer,
                Err(error) if page == 0 => return Err(error),
                Err(error) => {
                    (self.config.on_error)(&read_in_part(&mention.at, thread, &error.to_string()));
                    return Ok(latest);
                }
            };
            latest.extend(said(&answer, me));
            // 调用方只要最新的：随着各页读入，较旧的丢掉。
            let older = latest.len().saturating_sub(limit);
            latest.drain(..older);
            match next_cursor(&answer) {
                Some(next) => cursor = next.to_string(),
                None => return Ok(latest),
            }
        }
        let longer = format!("it has more than {MAX_PAGES} pages of {PAGE_MESSAGES} messages");
        (self.config.on_error)(&read_in_part(&mention.at, thread, &longer));
        Ok(latest)
    }

    /// `mention` 所在频道里在它之前直接发出的话，从旧到新，最多是最新的 `limit` 条：读
    /// `conversations.history` 的一页，Slack 按最新的在前返回（“The most recent messages in the time
    /// range are returned first”），除非其中大部分被剔除（例如加入频道的消息），否则包含 `limit`
    /// 条消息。这个方法把线程留给 `conversations.replies`（“To retrieve a message from a thread,
    /// check out conversations.replies”）。
    pub(super) async fn channel_history(&self, mention: &MessageRef, limit: usize) -> Result<Vec<Said>, ImError> {
        let me = self.me().await?;
        // `latest` 把 @ 消息本身排除在外：“If a message has the same timestamp as oldest or latest
        // it will not be included in the list”。
        let args = [
            ("channel", mention.at.chat.0.as_str()),
            ("latest", mention.id.0.as_str()),
            ("limit", PAGE_MESSAGES),
        ];
        let answer = self
            .call("conversations.history", &self.config.bot_token, &args, None)
            .await?;
        let mut latest = said(&answer, me);
        latest.truncate(limit);
        latest.reverse();
        Ok(latest)
    }

    /// 线程 `thread` 在 `mention` 之前的一页：`cursor` 指向的那一页，为空时是第一页。最多为限频等待
    /// `rate_limit_retries` 次。
    async fn replies_page(
        &self,
        mention: &MessageRef,
        thread: &ThreadId,
        cursor: &str,
        rate_limit_retries: u32,
    ) -> Result<Value, ImError> {
        // `latest` 把 @ 消息本身与之后的排除在外：“Only messages before this Unix timestamp will be
        // included in results”。
        let mut args = vec![
            ("channel", mention.at.chat.0.as_str()),
            ("ts", thread.0.as_str()),
            ("latest", mention.id.0.as_str()),
            ("limit", PAGE_MESSAGES),
        ];
        if !cursor.is_empty() {
            args.push(("cursor", cursor));
        }
        let token = &self.config.bot_token;
        self.call_retrying("conversations.replies", token, &args, None, rate_limit_retries)
            .await
            .map_err(ImError::from)
    }
}

/// `conversations.replies` 或 `conversations.history` 回应中说过的话，按回应中的顺序，
/// 包括其他机器人的消息：剔除机器人自己发的消息、编辑与加入，以及没有发送者或文本的消息。
fn said(answer: &Value, me: &Me) -> Vec<Said> {
    let Some(messages) = answer["messages"].as_array() else {
        return Vec::new();
    };
    messages
        .iter()
        .filter(|message| me.hears(message))
        .filter_map(|message| {
            let raw = text_of(message).filter(|raw| !raw.trim().is_empty())?;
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

/// `conversations.replies` 的回应 `answer` 之后一页的游标；线程最后一页的游标为空或缺失，此时为
/// `None`。
fn next_cursor(answer: &Value) -> Option<&str> {
    answer["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|cursor| !cursor.is_empty())
}

/// `at` 所在聊天的线程 `thread` 没有读到末尾时告诉运维人员的内容，以及原因 `why`：
/// 此时用的消息是已读到的消息中最新的，而不是整个线程中最新的。
fn read_in_part(at: &Destination, thread: &ThreadId, why: &str) -> ImError {
    ImError::Transport(format!(
        "slack conversations.replies: thread {thread} in {} was not read to its end, so its latest messages may be missing: {why}",
        at.chat
    ))
}
