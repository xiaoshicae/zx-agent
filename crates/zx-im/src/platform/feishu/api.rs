//! 开放 API：租户 token、等过频率限制的调用，以及调用没有成功的原因。

use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tokio::time::Instant;
use zx_util::random::random_u64;

use super::FeishuChannel;
use crate::platform::rate_limit::{RATE_LIMIT_RETRIES, RateLimitWaits, asked_wait};
use crate::platform::{UPLOAD_TIMEOUT, body_within, content_type_is};
use crate::{Attachment, ImError};

/// token 剩余时间少于这个值时续期；Go SDK 提前三分钟续期。
const TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);
/// 接受的 token 最长有效期；租户 token 最多有效两小时。
const MAX_TOKEN_LIFETIME: Duration = Duration::from_secs(24 * 3600);
/// 表示频率限制的错误码：网关返回的 99991400（频控指南）与消息 API 返回的 230020。
const RATE_LIMIT_CODES: [i64; 2] = [99_991_400, 230_020];
/// 给出触发频率限制后需等待秒数的头部。
const RATE_LIMIT_RESET: &str = "x-ogw-ratelimit-reset";

/// API 调用失败的原因。
pub(super) enum CallError {
    /// 飞书回应的错误码不是 0：它拒绝了调用，原因写在这里供运维人员查看，包括错误码。
    Refused(String),
    /// 没有收到能说明调用结果的回应，或者拿不到 token：密钥被拒，或 token 端点失败。
    Failed(ImError),
}

impl From<CallError> for ImError {
    fn from(error: CallError) -> Self {
        match error {
            CallError::Refused(message) => ImError::Transport(message),
            CallError::Failed(error) => error,
        }
    }
}

impl FeishuChannel {
    /// 租户 token，快过期时续期。密钥被拒是配置错误。
    async fn token(&self) -> Result<String, ImError> {
        let mut cached = self.token.lock().await;
        if let Some((token, until)) = cached.as_ref()
            && Instant::now() + TOKEN_MARGIN < *until
        {
            return Ok(token.clone());
        }
        let body = json!({
            "grant_type": "client_credentials",
            "client_id": self.config.app_id,
            "client_secret": self.config.app_secret,
        });
        let response = self
            .http
            .post(self.token_url.clone())
            .json(&body)
            .send()
            .await
            .map_err(|error| ImError::Transport(format!("feishu token: {error}")))?;
        let status = response.status();
        let answer: Value = response
            .json()
            .await
            .map_err(|error| ImError::Transport(format!("feishu token: HTTP {status}: {error}")))?;
        let (Some(0), Some(token), Some(secs)) = (
            answer["code"].as_i64(),
            answer["access_token"].as_str(),
            answer["expires_in"].as_u64(),
        ) else {
            let detail = answer["error_description"]
                .as_str()
                .or_else(|| answer["msg"].as_str())
                .unwrap_or("no description");
            let message = format!("feishu token: HTTP {status}, code {}: {detail}", answer["code"]);
            return Err(if status.is_client_error() {
                ImError::Config(message)
            } else {
                ImError::Transport(message)
            });
        };
        let lifetime = Duration::from_secs(secs).min(MAX_TOKEN_LIFETIME);
        *cached = Some((token.to_string(), Instant::now() + lifetime));
        Ok(token.to_string())
    }

    /// 资源 API 对 `path`（query 为 `args`）回应的文件，最多 `max_bytes`。回应是 JSON，
    /// 或状态不是成功时，视为拒绝，并带上错误码。
    pub(super) async fn resource(
        &self,
        path: &str,
        args: &[(&str, &str)],
        max_bytes: usize,
    ) -> Result<Vec<u8>, ImError> {
        let url = self.api_base.at(path, args);
        // 带上 query 来称呼，因为 query 说明请求的是哪种资源。
        let what = match url.query() {
            Some(query) => format!("feishu {path}?{query}"),
            None => format!("feishu {path}"),
        };
        let token = self.token().await?;
        let response = self
            .http
            .get(url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|error| ImError::Transport(format!("{what}: {error}")))?;
        let status = response.status();
        if !status.is_success() || content_type_is(&response, "application/json") {
            // 正文不是 JSON 时没有错误码；此时由状态说明失败原因。
            let answer: Option<Value> = response.json().await.ok();
            let code = answer.as_ref().map_or(Value::Null, |answer| answer["code"].clone());
            let detail = answer
                .as_ref()
                .and_then(|answer| answer["msg"].as_str())
                .unwrap_or("no message");
            return Err(ImError::Transport(format!(
                "{what}: HTTP {status}, code {code}: {detail}"
            )));
        }
        body_within(response, max_bytes)
            .await
            .map_err(|error| ImError::Transport(format!("{what}: {error}")))
    }

    /// 调用一个开放 API 方法，把 `args` 加进 query，有 JSON `body` 时一并发送。
    /// 遇到频率限制时等待后重试。
    pub(super) async fn api(
        &self,
        method: Method,
        path: &str,
        args: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value, CallError> {
        let url = self.api_base.at(path, args);
        self.answer(path, |token| {
            let request = self.http.request(method.clone(), url.clone()).bearer_auth(token);
            match body {
                Some(body) => request.json(body),
                None => request,
            }
        })
        .await
    }

    /// 为文件消息上传 `file`（`im/v1/files`，需要 `im:resource` 或 `im:resource:upload`），
    /// 返回它在飞书那边的 key。以 `stream` 类型上传，这是适用于任何文件的类型。
    pub(super) async fn upload(&self, file: &Attachment) -> Result<String, ImError> {
        const PATH: &str = "/open-apis/im/v1/files";
        let url = self.api_base.at(PATH, &[]);
        let fields = [("file_type", "stream"), ("file_name", file.name.as_str())];
        let form = Multipart::new(&fields, &file.name, &file.bytes);
        let answer = self
            .answer(PATH, |token| {
                self.http
                    .post(url.clone())
                    .timeout(UPLOAD_TIMEOUT)
                    .bearer_auth(token)
                    .header(CONTENT_TYPE, &form.content_type)
                    .body(form.body.clone())
            })
            .await?;
        answer["data"]["file_key"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| ImError::Transport(format!("feishu {PATH}: no file_key in the answer")))
    }

    /// `request` 带着租户 token 向 `path` 发出的请求得到的回应。遇到频率限制时在 `RateLimitWaits`
    /// 的范围内等待后重发；错误码不是 0 视为拒绝。
    async fn answer(&self, path: &str, request: impl Fn(&str) -> RequestBuilder) -> Result<Value, CallError> {
        let mut waits = RateLimitWaits::new(RATE_LIMIT_RETRIES);
        loop {
            let token = self.token().await.map_err(CallError::Failed)?;
            let response = request(&token)
                .send()
                .await
                .map_err(|error| CallError::Failed(ImError::Transport(format!("feishu {path}: {error}"))))?;
            let status = response.status();
            let asked = asked_wait(response.headers(), RATE_LIMIT_RESET);
            // 正文不是 JSON 时没有错误码；此时由状态说明失败原因。
            let answer: Option<Value> = response.json().await.ok();
            let code = answer.as_ref().and_then(|answer| answer["code"].as_i64());
            let limited =
                status == StatusCode::TOO_MANY_REQUESTS || code.is_some_and(|code| RATE_LIMIT_CODES.contains(&code));
            if limited {
                let what = format!("feishu {path}");
                let wait = waits
                    .next(asked, &what, &self.config.on_error)
                    .map_err(|why| CallError::Failed(ImError::Transport(format!("{what}: {why}"))))?;
                tokio::time::sleep(wait).await;
                continue;
            }
            return match (answer, code) {
                (Some(answer), Some(0)) => Ok(answer),
                (answer, code) => {
                    let detail = answer
                        .as_ref()
                        .and_then(|answer| answer["msg"].as_str())
                        .unwrap_or("no message");
                    Err(match code {
                        Some(code) => {
                            CallError::Refused(format!("feishu {path}: HTTP {status}, code {code}: {detail}"))
                        }
                        // 正文不是 JSON 或没有错误码时，无法说明调用结果。
                        None => CallError::Failed(ImError::Transport(format!(
                            "feishu {path}: HTTP {status}, no code: {detail}"
                        ))),
                    })
                }
            };
        }
    }
}

/// `multipart/form-data` 正文（RFC 7578）：先是文本字段，再是 `file` 下的一个文件。
struct Multipart {
    /// 正文的类型，带各部分之间的分隔符（boundary）。
    content_type: String,
    body: Vec<u8>,
}

impl Multipart {
    /// 先是文本 `fields`，再是文件 `name` 及其 `bytes`。
    fn new(fields: &[(&str, &str)], name: &str, bytes: &[u8]) -> Self {
        // 随机生成，使任何部分都不含它：“the boundary delimiter MUST NOT appear inside any of the
        // encapsulated parts”（RFC 2046，5.1.1）。
        let boundary = format!("zx-im-{:016x}{:016x}", random_u64(), random_u64());
        let mut body = Vec::with_capacity(bytes.len() + 512);
        for (field, value) in fields {
            let part = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n");
            body.extend_from_slice(part.as_bytes());
        }
        let head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
            quoted(name)
        );
        body.extend_from_slice(head.as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        Self {
            content_type: format!("multipart/form-data; boundary={boundary}"),
            body,
        }
    }
}

/// 把 `name` 作为带引号参数的值：引号、反斜杠与换行会结束参数或头部，替换为 `_`。
fn quoted(name: &str) -> String {
    name.chars()
        .map(|c| if matches!(c, '"' | '\\' | '\r' | '\n') { '_' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_multipart_body_holds_the_fields_then_the_file_between_boundaries() {
        let form = Multipart::new(
            &[("file_type", "stream"), ("file_name", "报告.md")],
            "报告.md",
            b"# done",
        );
        let boundary = form
            .content_type
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        let body = String::from_utf8(form.body).unwrap();
        let expected = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file_type\"\r\n\r\nstream\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file_name\"\r\n\r\n报告.md\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"报告.md\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n# done\r\n--{boundary}--\r\n"
        );
        assert_eq!(body, expected);
        // 每个正文都有自己的分隔符。
        let other = Multipart::new(&[], "a", b"");
        assert_ne!(other.content_type, form.content_type);
    }

    #[test]
    fn a_file_name_cannot_end_its_quoted_parameter() {
        assert_eq!(quoted("a\"b\\c\r\nd.txt"), "a_b_c__d.txt");
    }
}
