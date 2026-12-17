//! 驱动会话：带测试默认值的构建器 [`RunnerSetup`] 给出 [`Driven`]，它解引用为 `Session`；它的
//! `run`、`prompt`、`continue_run` 与 `compact` 把一次运行读到结束，把事件收集进 [`Collect`]，并用
//! [`Approver`] 回答审批请求；`session()` 复制一份记录。测试 `Run` 本身的测试调用 `Session::send`，
//! 并用会话自己的 `cancel()` 取消。

use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use zx_agent::agent::RunLimits;
use zx_agent::ai::retry::RetryPolicy;
use zx_agent::ai::{Message, Provider, ProviderError};
use zx_agent::compaction;
use zx_agent::events::{Event, EventKind, RunReport};
use zx_agent::input::{Input, PendingInput};
use zx_agent::policy::{ApprovalDecision, ApprovalMode};
use zx_agent::session::SessionError;
use zx_agent::tools::Tool;
use zx_agent::transcript::{LoadedTranscript, Transcript};
use zx_agent::{Agent, AgentConfig, Run, Session};

use crate::sessions::{Seed, Start, header};

/// 测试 agent 的角色：`provider` 的模型 `test-model`，带 `tools`。它没有系统提示词，
/// 所以它的运行不会添加 system 消息；系统提示词的测试自己设置。
pub fn config(provider: Arc<dyn Provider>, tools: Vec<Arc<dyn Tool>>) -> AgentConfig {
    AgentConfig {
        tools,
        ..AgentConfig::new(provider, "test-model")
    }
}

/// runner 测试在没有自行设置时使用的上限：30 个模型请求与 15 分钟，与无人值守 agent
/// 的一样（内核自己的默认值是不限）。
pub fn test_limits() -> RunLimits {
    RunLimits {
        max_model_requests: Some(30),
        timeout: Some(Duration::from_secs(900)),
        token_budget: None,
        cost_budget: None,
    }
}

/// 以毫秒级延迟重试，让重试测试保持快速。
pub fn fast_retry(max_retries: u32) -> RetryPolicy {
    RetryPolicy {
        max_retries,
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(50),
        ..RetryPolicy::default()
    }
}

/// 测试会话的构成，带测试默认值：不重试、无人值守预设的上限、内存中的新会话、没有摘要设置、
/// 没有人回答审批。用结构体更新语法覆盖字段，然后 `build`。由这份设置构造的 agent 创建或打开会话，
/// 与宿主的 agent 一样；会话在其头部指明的目录中工作。
pub struct RunnerSetup {
    /// agent 的角色。不使用其中的 `retry`、`limits` 与 `compaction`：由下面的字段给出，
    /// 这样测试只在一处设置每一项。它的 `store` 保存新会话；测试写好的会话在测试写入的地方打开。
    pub config: AgentConfig,
    /// 失败的响应如何重试；默认不重试。
    pub retry: RetryPolicy,
    /// 每次运行的上限：默认为 [`test_limits`]。
    pub limits: RunLimits,
    /// 何时以及如何摘要会话的上下文；默认从不自动摘要。
    pub compaction: compaction::Config,
    /// 运行所用的会话：默认为新会话。
    pub session: Start,
    /// 由谁回答运行的审批请求。设置了时，会话会等待回答，除非 `config.approval_mode` 另行指定，
    /// 等待两分钟。
    pub approver: Option<Arc<dyn Approver>>,
}

impl RunnerSetup {
    /// 围绕角色 `config` 的测试默认值。
    pub fn new(config: AgentConfig) -> Self {
        Self {
            config,
            retry: fast_retry(0),
            limits: test_limits(),
            compaction: compaction::Config::default(),
            session: Start::default(),
            approver: None,
        }
    }

    /// 会话，以及其运行的事件。对无法构造出会话的设置 panic；[`refusal`] 则给出原因。
    pub async fn build(self) -> (Driven, Arc<Collect>) {
        self.watched(None).await
    }

    /// 会话及其运行的事件；每读到一个事件就连同会话调用 `watch`，`watch` 可以取消会话。
    pub async fn build_with(self, watch: impl Fn(&Event, &Session) + Send + Sync + 'static) -> (Driven, Arc<Collect>) {
        self.watched(Some(Arc::new(watch))).await
    }

    async fn watched(self, watch: Option<Watch>) -> (Driven, Arc<Collect>) {
        let Self {
            mut config,
            retry,
            limits,
            compaction,
            session,
            approver,
        } = self;
        if approver.is_some() && config.approval_mode == ApprovalMode::Deny {
            config.approval_mode = ApprovalMode::Wait(APPROVAL_TIMEOUT);
        }
        config.retry = retry;
        config.limits = limits;
        config.compaction = compaction;
        let session = session_of(config, session)
            .await
            .unwrap_or_else(|error| panic!("the test's session cannot be made: {error:#}"));
        let events = Arc::new(Collect::default());
        let driven = Driven {
            session,
            events: events.clone(),
            watch,
            approver,
        };
        (driven, events)
    }
}

/// `start` 指明的会话，由角色为 `config` 的 agent 创建或打开。会话建好后 agent 就被丢弃：
/// 会话不再需要它。
async fn session_of(mut config: AgentConfig, start: Start) -> anyhow::Result<Session> {
    match start {
        Start::New(options) => Agent::new(config)?.create_session(options).await,
        Start::Open { store, id } => {
            config.store = store;
            Agent::new(config)?.open_session(&id).await
        }
    }
}

/// 为什么无法由 `config` 构造 agent。
pub fn refusal(config: AgentConfig) -> String {
    match Agent::new(config) {
        Ok(_) => panic!("an agent was made from the configuration"),
        Err(error) => format!("{error:#}"),
    }
}

/// 一个等待审批的调用，以运行宣布时的样子表示。
pub struct Asked {
    /// 调用的 ID。
    pub tool_call_id: String,
    /// 它调用的工具的名字。
    pub tool: String,
    /// 调用执行时会用的参数。
    pub args: Value,
    /// 策略为什么询问。
    pub reason: String,
}

/// 回答测试运行的审批请求，就像坐在前端的人那样：它作决定期间，运行继续被读取，
/// 所以运行的超时与取消仍然生效。
#[async_trait]
pub trait Approver: Send + Sync {
    /// 对 `request` 的回答；`None` 表示不回答。
    async fn confirm(&self, request: &Asked) -> Option<ApprovalDecision>;
}

/// 测试的运行等待其 [`Approver`] 的时长：足够长，保证审批者总是先回答；
/// 因此预期没有回答的测试应当不设审批者。
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// 测试在读到运行的每个事件时对它做什么；同时也拿到会话。
type Watch = Arc<dyn Fn(&Event, &Session) + Send + Sync>;

/// 一个会话，测试用一次调用启动它的运行，并把运行读到结束、收集事件、回答审批请求。
/// 其余一切都属于它解引用到的 [`Session`]：测试用 `cancel()` 取消运行，用 `send`
/// 启动一个自己读取的运行。与会话一样是句柄：它的克隆指向同一个会话。
#[derive(Clone)]
pub struct Driven {
    session: Session,
    events: Arc<Collect>,
    watch: Option<Watch>,
    approver: Option<Arc<dyn Approver>>,
}

/// 正在等待回答的审批请求：请求的 ID 与回答。
type Answering = Pin<Box<dyn Future<Output = (String, Option<ApprovalDecision>)> + Send>>;

impl Deref for Driven {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self.session
    }
}

impl Driven {
    /// 把 `message` 运行到结束。会话不接受这次运行（例如另一次运行正在进行）时 panic；
    /// [`Self::prompt`] 则返回那次拒绝。
    pub async fn run(&self, message: impl Into<Input>) -> RunReport {
        self.prompt(message).await.expect("the session takes the run")
    }

    /// 把 `message` 运行到结束。会话已在运行时返回忙碌。
    pub async fn prompt(&self, message: impl Into<Input>) -> Result<RunReport, SessionError> {
        let message: Input = message.into();
        Ok(self.read(self.session.send(message)?).await)
    }

    /// 不带新输入继续对话，直到结束。
    pub async fn continue_run(&self) -> Result<RunReport, SessionError> {
        Ok(self.read(self.session.continue_run()?).await)
    }

    /// 摘要对话中较早的前缀。
    pub async fn compact(&self) -> Result<compaction::Report, SessionError> {
        Ok(self.read(self.session.compact()?).await)
    }

    /// 会话记录当前状态的一份副本，供读取。
    pub fn transcript(&self) -> Transcript {
        self.session
            .with_transcript(copy_of)
            .expect("the transcript is read between runs")
    }

    /// 会话结尾那个失败回答的结构化错误。结尾是别的内容时 panic。
    pub fn provider_error(&self) -> ProviderError {
        match self.transcript().messages().last() {
            Some(Message::Assistant(message)) => message.provider_error.clone().expect("structured provider error"),
            other => panic!("expected a failed assistant message: {other:?}"),
        }
    }

    /// 把 `run` 读到结束，收集其事件并回答其审批请求。
    async fn read<T>(&self, mut run: Run<T>) -> T {
        // 审批者正在给出的回答；运行一次只请求一个审批。
        let mut answering: Option<Answering> = None;
        loop {
            tokio::select! {
                biased;
                (approval_id, decision) = answered(&mut answering) => {
                    answering = None;
                    if let Some(decision) = decision {
                        // 运行可能已经不再等待；那样的话，回答不会改变任何东西。
                        drop(self.session.resolve_approval(&approval_id, decision));
                    }
                }
                event = run.next() => match event {
                    Some(event) => {
                        self.events.emit(&event);
                        if let Some(watch) = &self.watch {
                            watch(&event, &self.session);
                        }
                        if let Some(asked) = self.ask(&event) {
                            answering = Some(asked);
                        }
                    }
                    None => break,
                },
            }
        }
        run.wait().await
    }

    /// 审批者对 `event` 所宣布请求的回答，前提是它宣布了请求且有人回答。
    fn ask(&self, event: &Event) -> Option<Answering> {
        let EventKind::ApprovalRequested {
            approval_id,
            tool_call_id,
            tool_name,
            args,
            reason,
        } = &event.event
        else {
            return None;
        };
        let approver = self.approver.clone()?;
        let approval_id = approval_id.clone();
        let asked = Asked {
            tool_call_id: tool_call_id.clone(),
            tool: tool_name.clone(),
            args: args.clone(),
            reason: reason.clone(),
        };
        Some(Box::pin(async move { (approval_id, approver.confirm(&asked).await) }))
    }
}

/// 正在给出的回答，到达时返回；没有回答时永不返回。
async fn answered(answering: &mut Option<Answering>) -> (String, Option<ApprovalDecision>) {
    match answering {
        Some(answer) => answer.await,
        None => std::future::pending().await,
    }
}

/// `transcript` 的只读副本：它的记录及其在树中的位置。
fn copy_of(transcript: &Transcript) -> Transcript {
    let loaded = LoadedTranscript {
        header: transcript.header().clone(),
        records: transcript
            .entries()
            .iter()
            .map(|entry| serde_json::to_string(entry).unwrap())
            .collect(),
        incomplete_tail_bytes: transcript.incomplete_tail_bytes(),
    };
    let mut copy = Transcript::snapshot(loaded).expect("a session's own records load");
    copy.branch(transcript.leaf_id())
        .expect("the leaf is one of the records");
    copy
}

/// `session` 已排队、没有被任何运行消费的输入，取出时去掉占位。
pub fn take_queued_inputs(session: &Session) -> Result<Vec<Input>, SessionError> {
    session
        .take_queued()
        .map(|queued| queued.into_iter().map(PendingInput::into_input).collect())
}

/// 测试驱动的各次运行的事件，按读取的顺序排列。
#[derive(Default)]
pub struct Collect(Mutex<Vec<Event>>);

impl Collect {
    fn emit(&self, event: &Event) {
        self.0.lock().unwrap().push(event.clone());
    }

    /// 带信封的事件。
    pub fn envelopes(&self) -> Vec<Event> {
        self.0.lock().unwrap().clone()
    }

    /// 不带信封的事件。
    pub fn events(&self) -> Vec<EventKind> {
        self.envelopes().into_iter().map(|event| event.event).collect()
    }

    /// 每个事件的种类，例如 `step_start`。
    pub fn kinds(&self) -> Vec<&'static str> {
        self.events().iter().map(EventKind::kind).collect()
    }

    /// 开始的任务步骤：`step_start` 事件。
    pub fn steps(&self) -> usize {
        self.kinds().iter().filter(|kind| **kind == "step_start").count()
    }
}

/// 在 `context` 的消息之后运行一条用户 `prompt`，预算为 10 个请求、不重试，
/// 这是大多数循环测试需要的默认值。运行使用一个以 `context` 开头的内存会话；结束后 `context`
/// 变为该会话的投影。返回报告与事件。
pub async fn run_prompt(config: AgentConfig, context: &mut Vec<Message>, prompt: &str) -> (RunReport, Arc<Collect>) {
    run_prompt_with(config, context, prompt, 10).await
}

/// 最多发 `max_model_requests` 个请求的 `run_prompt`。
pub async fn run_prompt_with(
    config: AgentConfig,
    context: &mut Vec<Message>,
    prompt: &str,
    max_model_requests: u32,
) -> (RunReport, Arc<Collect>) {
    let mut session = Seed::in_memory(header()).await;
    for message in context.iter() {
        session.append_message(message.clone()).await.unwrap();
    }
    let limits = RunLimits {
        max_model_requests: Some(max_model_requests),
        ..RunLimits::default()
    };
    let (runner, sink) = RunnerSetup {
        limits,
        session: session.into(),
        ..RunnerSetup::new(config)
    }
    .build()
    .await;
    let report = runner.run(prompt).await;
    *context = runner.transcript().messages();
    (report, sink)
}

/// 在一个新的内存会话上运行一条用户 `prompt`，其审批请求由 `approver` 回答。返回报告与事件。
pub async fn run_approved(config: AgentConfig, approver: Arc<dyn Approver>, prompt: &str) -> (RunReport, Arc<Collect>) {
    let (runner, events) = RunnerSetup {
        approver: Some(approver),
        ..RunnerSetup::new(config)
    }
    .build()
    .await;
    let report = runner.run(prompt).await;
    (report, events)
}
