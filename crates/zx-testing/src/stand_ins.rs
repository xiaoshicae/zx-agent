//! 测试交给被测代码的替身：请求开始时发出通知的 provider、改写回答的 provider、回显并统计调用次数的工具，
//! 以及测试直接调用钩子或工具时它们得到的上下文。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use zx_ai::provider::{event_channel, send_event};
use zx_ai::{AssistantMessage, EventReceiver, Provider, Request, StreamEvent, ToolDef};
use zx_core::RunContext;
use zx_core::hooks::HookContext;
use zx_core::input::{Input, InputQueues};
use zx_core::tools::{ExecutionMode, Tool, ToolContext, ToolOutput};

/// 请求开始时发出通知的 provider，用于需要运行已在进行、又不想等待固定时长的测试。
/// 它把每个请求交给它包装的 provider（例如编排好的那种），并记录下来。
pub struct NotifyingProvider {
    provider: Box<dyn Provider>,
    requests: Mutex<Vec<Request>>,
    /// 每个请求时都会通知，并为之后才来的等待者保留一个许可。
    pub started: Notify,
    /// 最新一个请求的取消 token。
    pub token: Mutex<Option<CancellationToken>>,
}

impl NotifyingProvider {
    /// 等到某个请求开始；发出请求的 `running` 先结束时 panic。需要运行已在进行的测试等待这一点，
    /// 而不是等待固定时长。
    pub async fn wait_for_start(&self, running: impl Future) {
        tokio::select! {
            () = self.started.notified() => {}
            _ = running => panic!("the run ended before its request started"),
        }
    }

    /// `provider`，在它的每个请求开始时发出通知。
    pub fn new(provider: impl Provider + 'static) -> Arc<Self> {
        Arc::new(Self {
            provider: Box::new(provider),
            requests: Mutex::new(Vec::new()),
            started: Notify::new(),
            token: Mutex::new(None),
        })
    }

    /// 到目前为止收到的每个请求，按顺序排列。
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Provider for NotifyingProvider {
    fn name(&self) -> &str {
        "notifying"
    }

    fn stream(&self, request: Request, cancel: CancellationToken) -> EventReceiver {
        *self.token.lock().unwrap() = Some(cancel.clone());
        self.requests.lock().unwrap().push(request.clone());
        let events = self.provider.stream(request, cancel);
        self.started.notify_one();
        events
    }
}

/// 像 `provider` 那样作答，但每个最终的回答先经 `edit` 改过：例如换成服务端报告的另一个模型名，
/// 或去掉用量。
pub struct EditingProvider {
    pub provider: Arc<dyn Provider>,
    pub edit: fn(&mut AssistantMessage),
}

impl Provider for EditingProvider {
    fn name(&self) -> &str {
        self.provider.name()
    }

    fn stream(&self, request: Request, cancel: CancellationToken) -> EventReceiver {
        let mut events = self.provider.stream(request, cancel);
        let edit = self.edit;
        let (mut tx, rx) = event_channel();
        tokio::spawn(async move {
            while let Some(mut event) = events.next().await {
                if let StreamEvent::End(message) = &mut event {
                    edit(message);
                }
                if send_event(&mut tx, event).await.is_err() {
                    break;
                }
            }
        });
        rx
    }
}

/// 睡眠 `ms` 后回显 `text`。运行期间可以注入排队的消息（`steer`、`follow_up`）
/// 或撤回一条排队的用户消息（`withdraw`），把 `progress` 中的每个字符串作为进度更新报告，并原样返回
/// `details` 与 `usage`。`panic` 让它 panic，`fail` 让它以该文本失败，`terminate`
/// 让它在执行后要求运行结束。
pub struct EchoTool {
    /// 模型调用它时用的名字。
    pub name: &'static str,
    /// 它的调用与其他调用一起时如何执行：除非测试另行指定，否则并行。
    pub mode: ExecutionMode,
    /// 它已执行的调用次数。
    pub calls: AtomicUsize,
    /// 工具所在会话的队列，在测试告诉它之后才有（`feeds`）。
    queues: OnceLock<Arc<InputQueues>>,
}

impl EchoTool {
    /// 名为 `name`、调用并行执行的工具。
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            mode: ExecutionMode::Parallel,
            calls: AtomicUsize::new(0),
            queues: OnceLock::new(),
        }
    }

    /// 让要求这样做的调用（`steer`、`follow_up`、`withdraw`）修改 `queues`，即工具所在会话的队列。
    /// 会话自己创建队列，所以测试要在会话存在之后才调用这里。
    pub fn feeds(&self, queues: &Arc<InputQueues>) {
        assert!(self.queues.set(queues.clone()).is_ok(), "a tool feeds one session");
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        self.name
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: self.name.to_string(),
            description: "Echo text".to_string(),
            parameters: json!({"type": "object"}),
        }
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.mode
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        for update in args.get("progress").and_then(Value::as_array).into_iter().flatten() {
            assert!(ctx.report_progress(update.as_str().unwrap_or_default()));
        }
        if let Some(ms) = args.get("ms").and_then(Value::as_u64) {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if let (Some(queues), Some(text)) = (self.queues.get(), args.get("steer").and_then(Value::as_str)) {
            queues.steer(text);
        }
        if let (Some(queues), Some(text)) = (self.queues.get(), args.get("follow_up").and_then(Value::as_str)) {
            queues.follow_up(text);
        }
        if let (Some(queues), Some(text)) = (self.queues.get(), args.get("withdraw").and_then(Value::as_str)) {
            assert!(queues.withdraw(&Input::from(text)), "{text:?} is not queued");
        }
        if args.get("panic").is_some() {
            panic!("tool bug");
        }
        if let Some(error) = args.get("fail").and_then(Value::as_str) {
            return Err(error.to_string());
        }
        let usage = match args.get("usage") {
            Some(usage) => Some(serde_json::from_value(usage.clone()).map_err(|error| error.to_string())?),
            None => None,
        };
        Ok(ToolOutput {
            content: args.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
            images: Vec::new(),
            is_error: false,
            terminate: args.get("terminate").and_then(Value::as_bool).unwrap_or(false),
            details: args.get("details").cloned(),
            usage,
        })
    }
}

/// 用于直接调用钩子的钩子上下文：名为 `session` 的会话中一次新的运行，在当前目录中。
pub fn hook_context() -> HookContext {
    HookContext::new(RunContext::new(
        "session".into(),
        PathBuf::from("."),
        CancellationToken::new(),
    ))
}

/// 用于在 `cwd` 中直接调用工具的工具上下文，没有任何东西会取消它。
pub fn tool_context(cwd: &Path) -> ToolContext {
    ToolContext::new(cwd.to_path_buf(), CancellationToken::new())
}
