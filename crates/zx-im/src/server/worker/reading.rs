//! 从平台读取、给模型看的内容：机器人加入之前那里说过的话、消息附带的图片，以及发送人的名字。

use zx_ai::Image;
use zx_app::builtin::images::fit;

use super::outlet::Outlet;
use crate::server::talk::{by, unusable};
use crate::server::timed;
use crate::{Addressee, ImageRef, MessageRef, UserId};

/// 对话第一次回答之前读取的消息数，来自机器人第一次被 @ 的线程，或它被 @ 的聊天：足以跟上讨论，
/// 又少到不会挤占上下文。
const HISTORY_MESSAGES: usize = 50;
/// 模型能看到的单条消息中的图片最多几张：几张截图，同时携带它们的请求（每张图片最大 4.5 MiB）
/// 也远在模型 API 接受的范围内。
const MAX_IMAGES: usize = 4;
/// 从平台取回的图片文件的最大大小（在按模型 API 的上限调整之前）：比手机拍的照片还大。
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

impl Outlet {
    /// 模型读到的 `text`：在群里前面加上发送人的名字，因为那里有好几个人说话。
    pub(super) async fn attributed(&self, sender: &UserId, text: &str) -> String {
        if self.key.at.thread.is_none() {
            return text.to_string();
        }
        let name = self.shared.name_of(self.channel.as_ref(), &self.key, sender).await;
        by(&name, text)
    }

    /// `message` 中模型能看到的图片，从平台取回并按模型 API 的上限调整；看不到的每张写一行原因：
    /// 超出 [`MAX_IMAGES`] 的、不是 API 接受的图片的，
    /// 以及没能在出站超时内取回的（后者也报告给运维人员）。
    pub(super) async fn images(&self, message: &MessageRef, attached: &[ImageRef]) -> (Vec<Image>, Vec<String>) {
        let mut images = Vec::new();
        let mut notes = Vec::new();
        for (index, image) in attached.iter().enumerate() {
            if index >= MAX_IMAGES {
                let reason = format!("the bot takes at most {MAX_IMAGES} images of a message");
                notes.push(unusable(image, &reason));
                continue;
            }
            let fetch = self.channel.image(message, image, MAX_IMAGE_BYTES);
            let bytes = match timed("fetch it", fetch).await {
                Ok(bytes) => bytes,
                Err(reason) => {
                    self.failed(format!("image {} of message {}: {reason}", image.name, message.id));
                    notes.push(unusable(image, &reason));
                    continue;
                }
            };
            match fit(bytes).await {
                Ok(fitted) => images.push(fitted.image),
                Err(reason) => notes.push(unusable(image, &reason)),
            }
        }
        (images, notes)
    }

    /// `mention`（开始对话第一个会话的那次 @ 机器人）之前说过的内容，按模型读取的形式：
    /// 这样第一次回答就知道它加入的是什么讨论。在别人开的线程里，读这个线程；对直接发在聊天里、
    /// 会开出线程的 @，读机器人上次在那里被 @ 之后聊天里说的内容，依据平台保存的消息，
    /// 而不是服务端自己的标记。私聊里没有，平台给不出时也没有，后者会报告。
    pub(super) async fn said_before(&self, mention: &MessageRef) -> Vec<String> {
        if self.key.at.thread.is_none() {
            return Vec::new();
        }
        let read = self.channel.history(mention, HISTORY_MESSAGES);
        let history = self
            .shared
            .bounded(Some(&self.key), "read what was said before", read)
            .await;
        // 失败已报告；对话在没有之前消息的情况下继续。
        let mut history = history.unwrap_or_default();
        if mention.at.thread.is_none() {
            // 之前的 @ 及更早的内容，属于那次 @ 的对话。
            let last = history.iter().rposition(|said| said.addressee == Addressee::Bot);
            history.drain(..last.map_or(0, |last| last + 1));
        }
        let mut earlier = Vec::new();
        for message in history {
            earlier.push(self.attributed(&message.sender, &message.text).await);
        }
        earlier
    }
}
