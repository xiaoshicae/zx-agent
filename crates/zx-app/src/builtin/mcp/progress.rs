//! 服务器在一次调用期间发来的进度通知：按调用分送，写成给用户看的文本。

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;

use rmcp::model::{ClientCapabilities, ClientConfig, Implementation, ProgressNotificationParam, ProgressToken};
use rmcp::service::NotificationContext;
use rmcp::{ClientHandler, RoleClient};
use tokio::sync::mpsc;
use zx_util::sync::lock;

/// 一次调用能缓存的进度更新条数，超出后丢弃服务器的通知：调用随到随读，
/// 超出这个数量的突发只会丢失一些更新。
const MAX_QUEUED_PROGRESS: usize = 16;

/// 标识 zx-agent，不声明任何可选能力：只使用工具。进度通知按 rmcp 给其请求的 token 交给所属的调用。
#[derive(Default)]
pub(super) struct Handler {
    progress: Mutex<HashMap<ProgressToken, mpsc::Sender<ProgressNotificationParam>>>,
}

impl Handler {
    /// 携带 `token` 的进度通知，持续到这些更新被丢弃为止。
    pub(super) fn subscribe(&self, token: ProgressToken) -> ProgressUpdates<'_> {
        let (sender, receiver) = mpsc::channel(MAX_QUEUED_PROGRESS);
        lock(&self.progress).insert(token.clone(), sender);
        ProgressUpdates {
            handler: self,
            token,
            receiver,
        }
    }
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("zx-agent", env!("CARGO_PKG_VERSION")),
        )
    }

    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let sender = lock(&self.progress).get(&params.progress_token).cloned();
        if let Some(sender) = sender {
            // 发给已结束调用的通知，或超出调用队列容量的通知，都被丢弃。每个通知由各自的任务处理，
            // 等待空位的任务会随服务器的发送速度不断堆积。
            sender.try_send(params).ok();
        }
        std::future::ready(())
    }
}

/// 一次调用的进度；丢弃它会让处理器不再保留它的通知。
pub(super) struct ProgressUpdates<'a> {
    handler: &'a Handler,
    token: ProgressToken,
    pub(super) receiver: mpsc::Receiver<ProgressNotificationParam>,
}

impl Drop for ProgressUpdates<'_> {
    fn drop(&mut self) {
        lock(&self.handler.progress).remove(&self.token);
    }
}

/// 一条进度通知贡献的那一行（pi: `message`，或 `Progress <n>/<total>`）。
pub(super) fn progress_text(update: &ProgressNotificationParam) -> String {
    match (&update.message, update.total) {
        (Some(message), _) if !message.is_empty() => message.clone(),
        (_, Some(total)) => format!("progress {}/{total}", update.progress),
        (_, None) => format!("progress {}", update.progress),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_lines_prefer_the_servers_message() {
        let update = |message: Option<&str>, progress: f64, total: Option<f64>| {
            let token = ProgressToken(rmcp::model::NumberOrString::Number(1));
            let mut update = ProgressNotificationParam::new(token, progress);
            if let Some(total) = total {
                update = update.with_total(total);
            }
            if let Some(message) = message {
                update = update.with_message(message);
            }
            update
        };
        assert_eq!(progress_text(&update(Some("step 1"), 1.0, Some(3.0))), "step 1");
        assert_eq!(progress_text(&update(Some(""), 2.0, Some(3.0))), "progress 2/3");
        assert_eq!(progress_text(&update(None, 2.5, None)), "progress 2.5");
    }
}
