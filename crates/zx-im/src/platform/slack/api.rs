//! Web API：带 token 的调用、等过限频，以及区分 Slack 的拒绝与没有收到回应的调用。

use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
use serde_json::{Value, json};

use super::{SETUP_ERRORS, SlackChannel};
use crate::platform::UPLOAD_TIMEOUT;
use crate::platform::rate_limit::{RATE_LIMIT_RETRIES, RateLimitWaits, asked_wait};
use crate::{Attachment, Destination, ImError, MessageId, MessageRef};

impl SlackChannel {
    /// 用 `token` 调用 Web API 方法，参数放在 query（`args`）或 JSON `body` 中。
    /// 遇到限频时等待后重试。转成 [`ImError`] 时，重试也无法修复的拒绝是配置错误。
    pub(super) async fn call(
        &self,
        method: &str,
        token: &str,
        args: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value, CallError> {
        self.call_retrying(method, token, args, body, RATE_LIMIT_RETRIES).await
    }

    /// [`Self::call`]，最多为限频等待 `rate_limit_retries` 次（`RateLimitWaits`）：次数用完、
    /// 不允许等待，或等待超出预算时，限频就是调用的错误。
    pub(super) async fn call_retrying(
        &self,
        method: &str,
        token: &str,
        args: &[(&str, &str)],
        body: Option<&Value>,
        rate_limit_retries: u32,
    ) -> Result<Value, CallError> {
        let url = self.api_base.at(&format!("/{method}"), args);
        let mut waits = RateLimitWaits::new(rate_limit_retries);
        loop {
            let request = self.http.post(url.clone()).bearer_auth(token);
            let request = match body {
                Some(body) => request.json(body),
                None => request,
            };
            let response = request
                .send()
                .await
                .map_err(|error| CallError::Failed(ImError::Transport(format!("slack {method}: {error}"))))?;
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let what = format!("slack {method}");
                let asked = asked_wait(response.headers(), RETRY_AFTER);
                let wait = waits
                    .next(asked, &what, &self.config.on_error)
                    .map_err(|why| CallError::Failed(ImError::Transport(format!("{what}: {why}"))))?;
                tokio::time::sleep(wait).await;
                continue;
            }
            let answer: Value = response.json().await.map_err(|error| {
                CallError::Failed(ImError::Transport(format!("slack {method}: HTTP {status}: {error}")))
            })?;
            if answer["ok"] == Value::Bool(true) {
                return Ok(answer);
            }
            return Err(CallError::Refused {
                method: method.to_string(),
                code: answer["error"].as_str().unwrap_or("no error code").to_string(),
            });
        }
    }

    pub(super) async fn post(
        &self,
        to: &Destination,
        text: &str,
        blocks: Option<Value>,
    ) -> Result<MessageRef, ImError> {
        self.post_message(to, &message_to(to, text, blocks)).await
    }

    /// 发出 `message`，发往 `to` 的 [`message_to`]。
    pub(super) async fn post_message(&self, to: &Destination, message: &Value) -> Result<MessageRef, ImError> {
        self.posts.turn(&to.chat.0).await?;
        let answer = self
            .call("chat.postMessage", &self.config.bot_token, &[], Some(message))
            .await?;
        let ts = answer["ts"]
            .as_str()
            .ok_or_else(|| ImError::Transport("slack chat.postMessage: no ts in the answer".into()))?;
        Ok(MessageRef {
            at: to.clone(),
            id: MessageId(ts.into()),
        })
    }

    /// 按外部上传的三个步骤把 `file` 发到 `to`：取得上传地址，把字节发到那里，
    /// 再把文件分享到聊天中（`to` 指明了线程时分享到线程里）。
    pub(super) async fn upload(&self, to: &Destination, file: &Attachment) -> Result<(), ImError> {
        let token = &self.config.bot_token;
        let length = file.bytes.len().to_string();
        let args = [("filename", file.name.as_str()), ("length", length.as_str())];
        let ticket = self.call("files.getUploadURLExternal", token, &args, None).await?;
        let (Some(upload_url), Some(file_id)) = (ticket["upload_url"].as_str(), ticket["file_id"].as_str()) else {
            return Err(ImError::Transport(
                "slack files.getUploadURLExternal: no upload_url or file_id in the answer".into(),
            ));
        };
        // 地址本身就授权了上传：Slack 的示例上传时不带 token，报错里也不能带着它。
        let sent = self
            .http
            .post(upload_url)
            .timeout(UPLOAD_TIMEOUT)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(file.bytes.clone())
            .send()
            .await
            .map_err(|error| ImError::Transport(format!("slack file upload: {}", error.without_url())))?;
        // “a non-200 response indicates a failure”（files.getUploadURLExternal）。
        if sent.status() != StatusCode::OK {
            return Err(ImError::Transport(format!("slack file upload: HTTP {}", sent.status())));
        }
        let mut body = json!({"files": [{"id": file_id, "title": file.name}], "channel_id": to.chat.0});
        if let Some(thread) = &to.thread {
            body["thread_ts"] = json!(thread.0);
        }
        self.call("files.completeUploadExternal", token, &[], Some(&body))
            .await?;
        Ok(())
    }

    /// 替换已发出的消息。不带 `blocks` 时，Slack 删除消息的 block 并显示 `text`（chat.update：“If
    /// the `text` argument is provided and `blocks` are not provided, the `blocks` will be
    /// removed”）。
    pub(super) async fn edit(&self, posted: &MessageRef, text: &str, blocks: Option<Value>) -> Result<(), ImError> {
        let mut body = json!({"channel": posted.at.chat.0, "ts": posted.id.0, "text": text});
        if let Some(blocks) = blocks {
            body["blocks"] = blocks;
        }
        self.call("chat.update", &self.config.bot_token, &[], Some(&body))
            .await?;
        Ok(())
    }
}

/// `chat.postMessage` 的参数：把 `text` 发到 `to`，显示为 `blocks`（有的话）。
pub(super) fn message_to(to: &Destination, text: &str, blocks: Option<Value>) -> Value {
    let mut message = json!({"channel": to.chat.0, "text": text});
    if let Some(thread) = &to.thread {
        message["thread_ts"] = json!(thread.0);
    }
    if let Some(blocks) = blocks {
        message["blocks"] = blocks;
    }
    message
}

/// Web API 调用失败的原因。
pub(super) enum CallError {
    /// Slack 回应 `ok: false`：它拒绝了调用，原因由 `code` 指明。
    Refused { method: String, code: String },
    /// 没有收到能说明调用结果的回应。
    Failed(ImError),
}

impl From<CallError> for ImError {
    /// 重试也无法修复的拒绝是配置错误。
    fn from(error: CallError) -> Self {
        match error {
            CallError::Refused { method, code } if SETUP_ERRORS.contains(&code.as_str()) => {
                ImError::Config(format!("slack {method}: {code}"))
            }
            CallError::Refused { method, code } => ImError::Transport(format!("slack {method}: {code}")),
            CallError::Failed(error) => error,
        }
    }
}
