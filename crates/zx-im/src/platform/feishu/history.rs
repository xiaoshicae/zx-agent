//! 对话中机器人第一次回答之前说过的话，经消息 API 读取：一个话题，或群里自上次 @ 机器人以来的消息。
//! 以应用身份读取群消息需要读取群里全部消息的权限（`im:message.group_msg`），这些 API
//! 的文档里写明了这一点。

use reqwest::Method;
use serde_json::Value;

use super::FeishuChannel;
use super::events::text_and_images;
use crate::platform::report;
use crate::{Addressee, ImError, MessageId, MessageRef, Said, ThreadId, UserId};

/// 消息列表一页要取的消息数：它给出的上限（`page_size`，“取值范围：1 ～ 50”）。
const PAGE_MESSAGES: &str = "50";

impl FeishuChannel {
    /// 根消息为 `root` 的话题在 `mention` 之前的消息，从旧到新，最多是最新的 `limit` 条：单独读取根消息以得到
    /// 它指向的话题，再读取话题消息的一页（最新的在前）。
    /// 根消息不指向任何话题时（例如话题之外的回复所引用的消息），就只有根消息本身。
    pub(super) async fn topic_history(
        &self,
        mention: &MessageRef,
        root: &ThreadId,
        limit: usize,
    ) -> Result<Vec<Said>, ImError> {
        let me = self.me().await;
        let root = self.message(&MessageId(root.0.clone())).await?;
        let mut latest = Vec::new();
        if let Some(topic) = root["thread_id"].as_str().filter(|topic| !topic.is_empty()) {
            let page = self
                .list(&[("container_id_type", "thread"), ("container_id", topic)])
                .await?;
            // `mention` 不在这一页里时，这一页都在它之后。文档没有说明根消息是否在其中。
            let replies = items(&page)
                .skip_while(|item| item["message_id"] != mention.id.0.as_str())
                .skip(1)
                .filter(|item| item["message_id"] != root["message_id"]);
            latest.extend(replies.filter_map(|item| self.said(item, me)));
        }
        latest.extend(self.said(&root, me));
        latest.truncate(limit);
        latest.reverse();
        Ok(latest)
    }

    /// `mention` 所在群里在它之前说过的话，从早到晚，至多最新的 `limit` 条：先读这条 @ 消息取得
    /// 它的时间，再读群里截至那时的一页消息，最新的在前。话题在这一页里只有根消息（“通过 chat
    /// 容器类型仅能获取到话题的根消息”）。
    pub(super) async fn group_history(&self, mention: &MessageRef, limit: usize) -> Result<Vec<Said>, ImError> {
        let me = self.me().await;
        let found = self.message(&mention.id).await?;
        let sent = sent_ms(&found)
            .ok_or_else(|| ImError::Transport(format!("feishu: message {} has no create_time", mention.id)))?;
        // `end_time` 以秒计：取 @ 消息所在秒的下一秒，无论边界是否包含在内，都能把那一秒纳入；
        // 那一秒内在 @ 之后到来的消息在下面剔除。
        let end = (sent / 1000 + 1).to_string();
        let chat = mention.at.chat.0.as_str();
        let page = self
            .list(&[
                ("container_id_type", "chat"),
                ("container_id", chat),
                ("end_time", &end),
            ])
            .await?;
        let before =
            |item: &&Value| item["message_id"] != mention.id.0.as_str() && sent_ms(item).is_some_and(|at| at <= sent);
        let mut latest: Vec<Said> = items(&page)
            .filter(before)
            .filter_map(|item| self.said(item, me))
            .collect();
        latest.truncate(limit);
        latest.reverse();
        Ok(latest)
    }

    /// 消息 API 给出的消息 `id`。
    async fn message(&self, id: &MessageId) -> Result<Value, ImError> {
        let path = format!("/open-apis/im/v1/messages/{}", id.0);
        let answer = self.api(Method::GET, &path, &[], None).await?;
        // 合并转发的消息在前，它包含的消息在后。
        answer["data"]["items"]
            .get(0)
            .cloned()
            .ok_or_else(|| ImError::Transport(format!("feishu {path}: no message in the answer")))
    }

    /// `container` 指向的聊天或话题中消息的一页，最新的在前。
    async fn list(&self, container: &[(&str, &str)]) -> Result<Value, ImError> {
        let mut args = vec![("sort_type", "ByCreateTimeDesc"), ("page_size", PAGE_MESSAGES)];
        args.extend_from_slice(container);
        Ok(self.api(Method::GET, "/open-apis/im/v1/messages", &args, None).await?)
    }

    /// 机器人的 open_id（@ 它时用的标识），向机器人信息 API 问一次；这个 API 不需要权限，
    /// 只需要机器人能力。拿不到时为 `None`，并会报告：此时不把任何消息当作发给机器人的。
    async fn me(&self) -> Option<&str> {
        if let Some(me) = self.me.get() {
            return Some(me.as_str());
        }
        let path = "/open-apis/bot/v3/info";
        let answer = match self.api(Method::GET, path, &[], None).await {
            Ok(answer) => answer,
            Err(error) => {
                report(self.config.on_error.as_ref(), &ImError::from(error));
                return None;
            }
        };
        match answer["bot"]["open_id"].as_str() {
            Some(id) => Some(self.me.get_or_init(|| id.to_string()).as_str()),
            None => {
                let missing = ImError::Transport(format!("feishu {path}: no open_id in the answer"));
                report(self.config.on_error.as_ref(), &missing);
                None
            }
        }
    }

    /// `item`（消息 API 给出的一条消息）说了什么、谁说的、对谁说的；已删除的、本应用发的，
    /// 或没有文本的（例如图片或卡片）为 `None`。
    fn said(&self, item: &Value, me: Option<&str>) -> Option<Said> {
        let sender = &item["sender"];
        // 应用以其 App ID 发消息。
        let own = sender["sender_type"] == "app" && sender["id"] == self.config.app_id.as_str();
        if own || item["deleted"] == true {
            return None;
        }
        let mentions = item["mentions"].as_array().map(Vec::as_slice).unwrap_or_default();
        let (kind, content) = (item["msg_type"].as_str()?, item["body"]["content"].as_str()?);
        let (text, _) = text_and_images(kind, content, mentions)?;
        if text.is_empty() {
            return None;
        }
        // @ 写的是被 @ 者的 open_id，机器人也一样。
        let addressee = if sender["sender_type"] != "user" {
            Addressee::Others
        } else if me.is_some_and(|me| mentions.iter().any(|mention| mention["id"] == me)) {
            Addressee::Bot
        } else if mentions.is_empty() {
            Addressee::Nobody
        } else {
            Addressee::Others
        };
        Some(Said {
            id: MessageId(item["message_id"].as_str()?.into()),
            sender: UserId(sender["id"].as_str()?.into()),
            text,
            addressee,
        })
    }
}

/// 列表回应中的消息。
fn items(page: &Value) -> impl Iterator<Item = &Value> {
    page["data"]["items"].as_array().into_iter().flatten()
}

/// When `item` was sent, in milliseconds ("消息生成的时间戳。单位：毫秒").
fn sent_ms(item: &Value) -> Option<u64> {
    item["create_time"].as_str()?.parse().ok()
}
