//! 把运行事件转成 `session/update` 通知，以及重放加载的会话中的对话。
//!
//! - `shown`：结束的工具调用显示的内容，输出显示为代码，编辑显示为 diff

mod shown;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    ClientCapabilities, CompactionId, CompactionStatus, CompactionUpdate, Content, ContentBlock, ContentChunk,
    ImageContent, Notice, NoticeSeverity, SessionId, SessionNotification, SessionUpdate, TextContent, ToolCall,
    ToolCallContent, ToolCallId, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use serde_json::Value;
use zx_ai::{
    AssistantMessage, ContentBlock as MessageBlock, Delta, Image, Message, Role, ToolCall as MessageCall,
    ToolResultMessage, UserMessage, UserMessageKind,
};
use zx_app::builtin::tools::{EDIT_FILE, READ_FILE, WRITE_FILE};
use zx_core::events::{ApprovalResult, Event, EventKind};
use zx_core::policy::PolicyDecision;
use zx_core::transcript::{EntryKind, ProjectedMessage, Transcript};
use zx_util::stdio::eprint_line;

pub(super) use self::shown::whole_call;
use self::shown::{result_content, text_content};
use super::tool_kind;
use crate::render::call_label;

/// agent 只能发给声明过的客户端的会话更新，以及这个客户端是否声明过。
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ClientSupport {
    /// `session.notices`：提示。没有声明时，提示写到 stderr，回答用户的提示则作为 agent 消息发送。
    notices: bool,
    /// `session.compaction`：每次摘要的状态。没有声明时不发送。
    compaction: bool,
}

impl ClientSupport {
    /// `capabilities` 所属的客户端在其 `initialize` 中声明了什么。
    pub(super) fn of(capabilities: &ClientCapabilities) -> Self {
        let session = capabilities.session.as_ref();
        Self {
            notices: session.is_some_and(|session| session.notices.is_some()),
            compaction: session.is_some_and(|session| session.compaction.is_some()),
        }
    }
}

/// 客户端打开的一个会话：连接，以及客户端对它的称呼。
pub(super) struct ClientSession {
    pub(super) cx: ConnectionTo<Client>,
    pub(super) id: SessionId,
}

impl ClientSession {
    pub(super) fn new(cx: &ConnectionTo<Client>, id: &SessionId) -> Self {
        Self {
            cx: cx.clone(),
            id: id.clone(),
        }
    }

    /// 把关于会话的 `update` 发给客户端。
    ///
    /// SDK 把它放进队列，不设上限也不等待（`send_notification` 把它放进无界通道）：客户端不再读取
    /// stdout 时，流式更新会在内存中堆积，尽管运行本身的事件是有界的。要设上限需要能等待的发送，而 SDK
    /// 没有提供。
    pub(super) fn send(&self, update: SessionUpdate) {
        let notification = SessionNotification::new(self.id.clone(), update);
        if let Err(error) = self.cx.send_notification(notification) {
            // 连接正在断开；进行中的操作仍会结束，其响应会说明结果。
            eprint_line(&format!("[acp] cannot send a session update: {error}"));
        }
    }
}

/// 把运行事件转成 `session/update` 通知。每个回合拥有自己运行的更新。
pub(super) struct Updates {
    session: ClientSession,
    cwd: PathBuf,
    client: ClientSupport,
    /// 进行中的回答已流式发送过文本，所以回答结束时不必重复。
    wrote_text: bool,
    /// 进行中的工具调用的参数，按调用编号存放，供其结果使用。
    calls: HashMap<String, Value>,
}

impl Updates {
    /// 在 `cwd` 中工作的 `session` 的更新；`client` 说明客户端能展示什么。
    pub(super) fn new(session: ClientSession, cwd: PathBuf, client: ClientSupport) -> Self {
        Self {
            session,
            cwd,
            client,
            wrote_text: false,
            calls: HashMap::new(),
        }
    }

    /// 更新所属的会话。
    pub(super) fn session(&self) -> &ClientSession {
        &self.session
    }

    fn send(&self, update: SessionUpdate) {
        self.session.send(update);
    }

    fn text_chunk(text: &str) -> ContentChunk {
        ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
    }

    /// 协议所承载形式的 `image`。
    fn image_block(image: &Image) -> ContentBlock {
        ContentBlock::Image(ImageContent::new(image.data.clone(), image.mime_type.clone()))
    }

    /// 把 `transcript` 中的对话重放给加载会话的客户端：即回合运行时它本会看到的内容，
    /// 只是不流式发送。这包括分支上的每个回合，也包括模型读到的内容中已由摘要代替的那些。
    ///
    /// 用户的提示词及其图片、回答及其思考、工具调用及其结果；扩展的消息在它要求显示时也重放。
    /// 摘要与让模型续写的消息是给模型的，不是用户说的话。
    pub(super) fn replay(&self, transcript: &Transcript) {
        let projection = transcript.raw_projection();
        for (index, item) in projection.iter().enumerate() {
            match &item.message {
                Message::User(UserMessage {
                    content,
                    images,
                    kind: UserMessageKind::Prompt,
                    ..
                }) => {
                    if !content.is_empty() {
                        self.send(SessionUpdate::UserMessageChunk(Self::text_chunk(content)));
                    }
                    for image in images {
                        self.send(SessionUpdate::UserMessageChunk(ContentChunk::new(Self::image_block(
                            image,
                        ))));
                    }
                }
                Message::User(UserMessage {
                    content,
                    kind: UserMessageKind::Custom,
                    ..
                }) => {
                    if let Some(EntryKind::CustomMessage(message)) =
                        transcript.get(&item.entry_id).map(|entry| &entry.kind)
                        && message.display
                    {
                        self.send(SessionUpdate::UserMessageChunk(Self::text_chunk(content)));
                    }
                }
                Message::User(UserMessage {
                    kind: UserMessageKind::ContinueAnswer | UserMessageKind::Summary,
                    ..
                })
                | Message::ToolResult(_)
                | Message::System(_) => {}
                Message::Assistant(message) => {
                    for block in &message.content {
                        match block {
                            MessageBlock::Text { text } if !text.is_empty() => {
                                self.send(SessionUpdate::AgentMessageChunk(Self::text_chunk(text)));
                            }
                            MessageBlock::Thinking { thinking, .. } if !thinking.is_empty() => {
                                self.send(SessionUpdate::AgentThoughtChunk(Self::text_chunk(thinking)));
                            }
                            MessageBlock::Text { .. } | MessageBlock::Thinking { .. } => {}
                            MessageBlock::ToolCall(MessageCall {
                                id,
                                name,
                                arguments: args,
                                ..
                            }) => {
                                let call = self.recorded_call(id, name, args, &projection[index + 1..]);
                                self.send(SessionUpdate::ToolCall(call));
                            }
                        }
                    }
                }
            }
        }
    }

    /// 把记录的调用作为一条更新：之后的消息中有它的结果时带上结果，否则仍是待处理，
    /// 由下一次运行解决。
    fn recorded_call(&self, id: &str, name: &str, args: &Value, later: &[ProjectedMessage]) -> ToolCall {
        let call = self.call(id, name, args);
        let result = later.iter().find_map(|item| match &item.message {
            Message::ToolResult(result) if result.tool_call_id == id => Some(result),
            _ => None,
        });
        match result {
            Some(result) => {
                let (status, content, raw_output) = self.result_fields(Some(args), result);
                call.status(status).content(content).raw_output(raw_output)
            }
            None => call.status(ToolCallStatus::Pending),
        }
    }

    /// 客户端列出的调用：标题、类别、原始输入与位置。
    fn call(&self, id: &str, name: &str, args: &Value) -> ToolCall {
        ToolCall::new(ToolCallId::new(id), call_label(name, args))
            .kind(tool_kind(name))
            .raw_input(args.clone())
            .locations(self.locations(name, args))
    }

    /// 结果报告的内容：状态、客户端显示的内容（图片放在最后）以及原始输出。
    fn result_fields(
        &self,
        args: Option<&Value>,
        result: &ToolResultMessage,
    ) -> (ToolCallStatus, Vec<ToolCallContent>, Value) {
        let status = if result.is_error {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        };
        let mut content = result_content(result, args, &self.cwd);
        content.extend(
            result
                .images
                .iter()
                .map(|image| ToolCallContent::Content(Content::new(Self::image_block(image)))),
        );
        let raw_output = result
            .details
            .clone()
            .unwrap_or_else(|| Value::String(result.content.clone()));
        (status, content, raw_output)
    }

    fn tool_update(&self, id: &str, fields: ToolCallUpdateFields) {
        self.send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            ToolCallId::new(id),
            fields,
        )));
    }

    /// 调用操作的文件，供显示位置的客户端使用：内置文件工具的 `path` 参数，
    /// 以会话的目录为基准转成绝对路径。客户端会把位置当作文件打开，而 `ls`、`find`、`grep`
    /// 或其他工具的 `path` 可能是目录，所以这些调用没有位置。
    fn locations(&self, name: &str, args: &Value) -> Vec<ToolCallLocation> {
        if ![READ_FILE, EDIT_FILE, WRITE_FILE].contains(&name) {
            return Vec::new();
        }
        call_file(args, &self.cwd)
            .map(ToolCallLocation::new)
            .into_iter()
            .collect()
    }

    /// 流式发送的回答文本，回答结束时就不必重复。
    fn text_streamed(&mut self, text: &str) {
        self.wrote_text = true;
        self.send(SessionUpdate::AgentMessageChunk(Self::text_chunk(text)));
    }

    /// 回答结束：没有流式发送过文本时发送其文本。其中的调用在各自开始时记下，
    /// 运行中的每个调用都在结果之前开始。
    fn answer_ended(&self, message: &AssistantMessage) {
        let text = message.text();
        if !self.wrote_text && !text.is_empty() {
            self.send(SessionUpdate::AgentMessageChunk(Self::text_chunk(&text)));
        }
    }

    /// 调用开始：客户端把它列为待处理。
    fn tool_started(&mut self, tool_call_id: &str, tool_name: &str, args: &Value) {
        self.calls.insert(tool_call_id.to_string(), args.clone());
        self.send(SessionUpdate::ToolCall(
            self.call(tool_call_id, tool_name, args).status(ToolCallStatus::Pending),
        ));
    }

    /// 运行中的调用报告了进度：客户端一直显示它，直到结果取而代之。
    fn tool_progress(&self, tool_call_id: &str, text: &str) {
        self.tool_update(
            tool_call_id,
            ToolCallUpdateFields::new().content(vec![text_content(text)]),
        );
    }

    /// 调用结束：它的状态、显示的内容与原始输出。
    fn tool_ended(&mut self, result: &ToolResultMessage) {
        let args = self.calls.remove(&result.tool_call_id);
        let (status, content, raw_output) = self.result_fields(args.as_ref(), result);
        self.tool_update(
            &result.tool_call_id,
            ToolCallUpdateFields::new()
                .status(status)
                .content(content)
                .raw_output(raw_output),
        );
    }

    /// 发给客户端的提示，由其背后的错误或原因描述；客户端不展示提示时写到 stderr。
    fn notice(&self, severity: NoticeSeverity, title: impl Into<String>, description: &str) {
        let title = title.into();
        if self.client.notices {
            self.send(SessionUpdate::Notice(
                Notice::new(severity, title).description(description.to_string()),
            ));
        } else {
            eprint_line(&format!("[acp] {title}: {description}"));
        }
    }

    /// 告诉客户端它请求的摘要找不到可摘要的内容：发一条提示；客户端不展示提示时发一条 agent 消息，
    /// 因为这是在回答用户。
    pub(super) fn nothing_to_compact(&self) {
        const TITLE: &str = "Nothing to summarize";
        const WHY: &str = "no part of the conversation is old enough yet";
        if self.client.notices {
            self.notice(NoticeSeverity::Info, TITLE, WHY);
        } else {
            self.send(SessionUpdate::AgentMessageChunk(Self::text_chunk(&format!(
                "{TITLE}: {WHY}."
            ))));
        }
    }

    /// 以 `run_id` 运行的摘要的状态，发给展示它的客户端。
    fn compaction_update(&self, run_id: &str, status: CompactionStatus, error: Option<&str>) {
        if !self.client.compaction {
            return;
        }
        let update = CompactionUpdate::new(CompactionId::new(run_id), status);
        let update = match error {
            Some(error) => update.error(error.to_string()),
            None => update,
        };
        self.send(SessionUpdate::CompactionUpdate(update));
    }
}

/// 调用的 `args` 中 `path` 参数指明的文件，以 `cwd` 为基准的绝对路径。
fn call_file(args: &Value, cwd: &Path) -> Option<PathBuf> {
    args.get("path").and_then(Value::as_str).map(|path| cwd.join(path))
}

impl Updates {
    /// 把运行的 `event` 所表示的内容发给客户端。
    #[expect(clippy::too_many_lines, reason = "one arm per event variant")]
    pub(super) fn emit(&mut self, event: &Event) {
        match &event.event {
            EventKind::MessageStart { role: Role::Assistant } => self.wrote_text = false,
            EventKind::MessageUpdate {
                delta: Delta::Text { text },
            } => self.text_streamed(text),
            EventKind::MessageUpdate {
                delta: Delta::Thinking { text },
            } => self.send(SessionUpdate::AgentThoughtChunk(Self::text_chunk(text))),
            EventKind::MessageEnd {
                message: Message::Assistant(message),
                ..
            } => self.answer_ended(message),
            EventKind::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => self.tool_started(tool_call_id, tool_name, args),
            // 策略放行的调用，或客户端批准的调用，现在开始运行。
            EventKind::ToolDecision {
                tool_call_id,
                decision: PolicyDecision::Allow,
                ..
            }
            | EventKind::ApprovalResolved {
                tool_call_id,
                approval: ApprovalResult::AllowOnce | ApprovalResult::AllowSession | ApprovalResult::Remembered,
                ..
            } => self.tool_update(
                tool_call_id,
                ToolCallUpdateFields::new().status(ToolCallStatus::InProgress),
            ),
            EventKind::ToolExecutionUpdate {
                tool_call_id, content, ..
            } => self.tool_progress(tool_call_id, content),
            EventKind::MessageEnd {
                message: Message::ToolResult(result),
                ..
            } => self.tool_ended(result),
            EventKind::RetryScheduled {
                retry,
                max_retries,
                delay_ms,
                error,
            } => self.notice(
                NoticeSeverity::Warning,
                format!("Retrying the model request ({retry}/{max_retries}) in {delay_ms}ms"),
                error,
            ),
            EventKind::ContextOverflow { error } => self.notice(
                NoticeSeverity::Warning,
                "The context is too long for the model; summarizing before another attempt",
                error,
            ),
            EventKind::HookFailed { hook, phase, error } => {
                self.notice(NoticeSeverity::Error, format!("Hook {hook} failed in {phase}"), error);
            }
            EventKind::CompactionStart { .. } => {
                self.compaction_update(&event.run_id, CompactionStatus::InProgress, None);
            }
            EventKind::CompactionEnd { .. } => {
                self.compaction_update(&event.run_id, CompactionStatus::Completed, None);
            }
            EventKind::CompactionFailed { error, .. } => {
                self.compaction_update(&event.run_id, CompactionStatus::Failed, Some(error));
            }
            EventKind::RunStart { .. }
            | EventKind::RunEnd { .. }
            | EventKind::AttemptStart { .. }
            | EventKind::StepStart { .. }
            | EventKind::RequestStart { .. }
            | EventKind::MessageStart { .. }
            | EventKind::MessageUpdate { .. }
            | EventKind::MessageEnd { .. }
            | EventKind::ToolDecision { .. }
            | EventKind::ApprovalRequested(_)
            | EventKind::ApprovalResolved { .. }
            | EventKind::ToolExecutionEnd { .. }
            | EventKind::StepEnd { .. }
            | EventKind::AttemptEnd { .. }
            | EventKind::ContextEdited { .. }
            | EventKind::CustomEntry { .. }
            | EventKind::ToolCallRecovered { .. } => {}
        }
    }
}
