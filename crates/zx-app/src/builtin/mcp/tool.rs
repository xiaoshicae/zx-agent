//! 服务器的一个工具：调用它、在调用被放弃时告知服务器，以及把结果转换成模型看到的输出。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, CancelledNotificationParam, ClientRequest, ContentBlock,
    RequestId, ResourceContents, ServerResult,
};
use rmcp::service::{Peer, PeerRequestOptions, ServiceError};
use serde_json::{Map, Value};
use zx_core::tools::{Effects, Tool, ToolContext, ToolOutput};

use super::config::Address;
use super::progress::progress_text;
use super::{Client, fault, service_error};
use crate::builtin::images;
use crate::builtin::tools::truncate::truncate_head_noted;
use crate::builtin::tools::unless_cancelled;

/// 等待服务器接收“请求已放弃”通知的最长时间。这个通知只是礼节，让传输层能关闭该请求的流；
/// 需要回答的那个调用已经不在了。
const GIVE_UP_TIMEOUT: Duration = Duration::from_secs(10);

/// 服务器的一个工具，按模型看到的样子。
pub(super) struct McpTool {
    pub(super) name: String,
    pub(super) description: String,
    /// 参数的 schema，与服务器给出的一致。
    pub(super) parameters: Value,
    /// 服务器给这个工具起的名字。
    pub(super) remote: String,
    pub(super) server: String,
    pub(super) address: Address,
    pub(super) client: Arc<Client>,
    /// 每个进度通知都会重新计时。
    pub(super) timeout: Duration,
    /// 有副作用，除非宿主信任服务器关于这个工具只读的注解。
    pub(super) effects: Effects,
}

impl McpTool {
    /// 失败调用的错误，按 [`service_error`] 的写法，与结果一样受长度限制。
    fn failed(&self, error: &ServiceError) -> String {
        let text = self.address.hide(&service_error(error));
        fault(
            &self.server,
            format_args!("{} failed: {}", self.remote, truncate_head_noted(&text, "error")),
        )
    }

    /// 发送调用并等待结果，行为如 [`Tool::execute`] 对这个工具的说明。
    async fn call(&self, arguments: Map<String, Value>, ctx: &ToolContext) -> Result<CallToolResult, String> {
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(
            CallToolRequestParams::new(self.remote.clone()).with_arguments(arguments),
        ));
        let options = PeerRequestOptions::with_timeout(self.timeout).reset_timeout_on_progress();
        let peer = self.client.peer();
        let handle = peer
            .send_cancellable_request(request, options)
            .await
            .map_err(|error| self.failed(&error))?;
        let unanswered = Unanswered {
            peer,
            request_id: Some(handle.id.clone()),
        };
        // rmcp 给每个请求一个进度 token；服务器的通知带着它回来，由分发器交给这个订阅。
        let mut updates = self.client.service().subscribe(handle.progress_token.clone());
        let answered = handle.await_response();
        tokio::pin!(answered);
        let answer = loop {
            tokio::select! {
                answer = &mut answered => break answer,
                Some(update) = updates.receiver.recv() => {
                    // 进度队列满了只会丢掉这一条更新。
                    ctx.report_progress(progress_text(&update));
                }
                () = ctx.cancel.cancelled() => {
                    // 丢弃 `unanswered` 就会通知服务器。
                    return Err(fault(
                        &self.server,
                        format_args!("the call to {} was cancelled", self.remote),
                    ));
                }
            }
        };
        // 已有回答，或已被 rmcp 放弃：调用超时时 rmcp 会自己通知服务器。
        unanswered.settle();
        match answer {
            Ok(ServerResult::CallToolResult(result)) => Ok(result),
            Ok(_) => Err(fault(
                &self.server,
                format_args!("{} answered with a result of another kind", self.remote),
            )),
            Err(ServiceError::Timeout { timeout }) => Err(fault(
                &self.server,
                format_args!("{} did not answer within {timeout:?}", self.remote),
            )),
            Err(error) => Err(self.failed(&error)),
        }
    }
}

/// 已发出、还没有回答的请求。在这个状态下被丢弃时，它通知服务器放弃这个请求：
/// 调用发现自己的取消令牌被触发时如此，调用的 future 被丢弃时也如此；循环丢弃被取消运行的调用时，
/// 这些调用并不会察觉。
struct Unanswered<'a> {
    peer: &'a Peer<RoleClient>,
    /// 请求不再需要放弃时为 `None`。
    request_id: Option<RequestId>,
}

impl Unanswered<'_> {
    /// 请求已自行结束：没有什么要放弃的。
    fn settle(mut self) {
        self.request_id = None;
    }
}

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        // 生成 Tokio 任务需要运行时；没有运行时反正也发不出任何东西。
        let (Some(request_id), Ok(_)) = (self.request_id.take(), tokio::runtime::Handle::try_current()) else {
            return;
        };
        let peer = self.peer.clone();
        // 不等待：会等它的那个调用已经没了。通知发出、发现连接已关闭或等待超时时，任务结束。
        tokio::spawn(async move { give_up(&peer, request_id).await });
    }
}

/// 通知服务器 agent 放弃了请求 `request_id`，最多等待 [`GIVE_UP_TIMEOUT`]。
/// 正是这条通知让传输层关闭该请求的流；没能及时发出的，也没有别的事可做，所以不需要它的结果。
async fn give_up(peer: &Peer<RoleClient>, request_id: RequestId) {
    let notice = peer.notify_cancelled(CancelledNotificationParam::new(
        Some(request_id),
        Some("cancelled by the agent".to_string()),
    ));
    let _ = tokio::time::timeout(GIVE_UP_TIMEOUT, notice).await;
}

/// 一个结果的工具输出：文本块原样保留，模型读不了的内容写成一行说明，没有其他内容时给出结构化结果，
/// 以上都有上限；图片按模型 API 的限制调整后放在文本旁边；以及服务器是否报告了错误。
/// 无法调整到限制内的图片在文本里写成一行，说明原因。
async fn output_of(result: &CallToolResult) -> ToolOutput {
    let mut images = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    for block in &result.content {
        parts.push(match block {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::Image(image) => match images::fit_base64(&image.data).await {
                Ok(fitted) => {
                    images.push(fitted.image);
                    continue;
                }
                Err(reason) => format!("[image {} omitted: {reason}]", image.mime_type),
            },
            ContentBlock::Audio(audio) => format!("[audio {} omitted]", audio.mime_type),
            ContentBlock::ResourceLink(link) => format!("[resource {} ({})]", link.uri, link.name),
            ContentBlock::Resource(embedded) => match &embedded.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => format!("[resource {uri}]\n{text}"),
                ResourceContents::BlobResourceContents { uri, mime_type, .. } => format!(
                    "[resource {uri}: binary {} omitted]",
                    mime_type.as_deref().unwrap_or("data")
                ),
                // `ResourceContents` 是 non-exhaustive 的。
                _ => "[resource of an unknown kind omitted]".to_string(),
            },
            // `ContentBlock` 是 non-exhaustive 的。
            _ => "[content of an unknown kind omitted]".to_string(),
        });
    }
    if parts.is_empty()
        && let Some(structured) = &result.structured_content
    {
        parts.push(structured.to_string());
    }
    if parts.is_empty() && images.is_empty() {
        parts.push("(no content)".to_string());
    }
    ToolOutput {
        content: truncate_head_noted(&parts.join("\n"), "result"),
        images,
        // 缺省即为 false。
        is_error: result.is_error == Some(true),
        ..ToolOutput::default()
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> String {
        self.description.clone()
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    /// 有副作用，这样被打断的调用会报告为可能已改变状态；除非宿主信任服务器对这个工具只读的标注。
    fn effects(&self) -> Effects {
        self.effects
    }

    /// 调用的进度通知作为进度更新交给 `ctx`，并重新开始计算超时。遇到 `ctx.cancel`，或在 `timeout`
    /// 内既没有回答也没有进度时，停止等待。被取消的调用，
    /// 或在回答到来前被丢弃的调用（循环丢弃被取消运行的调用时就是这样），会用
    /// `notifications/cancelled` 在服务器一侧结束请求，这也会关闭该请求的流。
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
        let Value::Object(arguments) = args else {
            return Err("the arguments must be a JSON object".to_string());
        };
        let result = self.call(arguments, ctx).await?;
        unless_cancelled(ctx, output_of(&result)).await.ok_or_else(|| {
            format!(
                "the call to {} was cancelled while its images were prepared",
                self.remote
            )
        })
    }
}
