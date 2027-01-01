//! 一段由前端共用的对话，以及它的运行。会话由 [`Agent`](crate::Agent) 创建。
//!
//! - `run`：[`Run`]，进行中的一次提示、续跑或摘要：它的事件与结果
//!
//! 运行取得运行器的所有权，跨 await 不持有锁。运行结束或被丢弃时（包括因 panic），
//! 它的租约会归还运行器。

mod run;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use self::run::EVENT_BUFFER;
pub use self::run::Run;
use crate::ai::{Provider, Reasoning};
use crate::compaction;
use crate::events::Event;
use crate::input::{InputQueues, PendingInput};
use crate::policy::{ApprovalDecision, ApprovalGate};
use crate::runner::{RunLink, Runner, RunnerConfig, Start};
use crate::sync::lock;
use crate::tools::ActiveTools;
use crate::transcript::{CustomMessage, CustomType, Transcript, TranscriptName};

/// 新会话开始时带的内容。
#[derive(Clone, Debug)]
pub struct SessionOptions {
    /// 会话的工具与钩子在哪里工作，现在以及之后每次再打开时都是：会话的头部记下它，
    /// 列出时可以只要某个目录的会话。相对路径在创建会话时以进程的当前目录为基准。
    pub cwd: PathBuf,
    /// 宿主对会话的说明，例如它的租户或所属的聊天。头部保存它们，列出时可以只要带给定标签的会话。
    pub labels: BTreeMap<String, String>,
}

impl SessionOptions {
    /// 在 `cwd` 中工作、没有标签的会话。
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            labels: BTreeMap::new(),
        }
    }
}

/// 会话 API 的错误。运行中的失败留在运行或摘要的报告中。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    /// 运行、摘要或换模型与进行中的操作重叠；它从不排队。
    #[error("session is running; queue input with queues().steer or queues().follow_up")]
    Busy,
    /// 模型 ID 必须至少包含一个非空白字符。
    #[error("model ID must not be empty")]
    InvalidModel,
    /// provider 的名字（[`Provider::name`]）必须至少包含一个非空白字符：每个请求都以它为名记录。
    #[error("provider name must not be empty")]
    InvalidProvider,
    /// 切换分支所指的条目不在会话中。
    #[error("no entry with that ID in the session")]
    EntryNotFound,
    /// 会话无法记录一个条目。存储失败时，会话在这次操作结束后自行关闭，agent 再从存储中打开它；
    /// 会话在写入之前就拒绝的条目（例如数据嵌套过深、无法读回的自定义记录）不会让它关闭。
    #[error("cannot write the session: {0}")]
    WriteFailed(String),
    /// 没有这个 ID 的审批请求在等待回答：它已经被回答、没有人及时回答，或所属运行已被取消。
    #[error("no approval request with that ID is waiting")]
    UnknownApproval,
    /// 会话已关闭：agent 关闭了它（[`Agent::close_session`](crate::Agent::close_session)），
    /// 或者因为记录无法再写入而自行关闭。它的记录留在存储中，
    /// agent 可以从那里再次打开它（[`Agent::open_session`](crate::Agent::open_session)）。
    #[error("session is closed; the agent opens it again from its storage")]
    Closed,
}

enum State {
    // 只有空闲时才需要完整的运行器，所以让状态枚举保持小巧。
    Idle(Box<Runner>),
    /// 一个操作持有运行器：运行或摘要（由令牌取消），或空闲时读写会话的短操作（没有令牌）。
    Leased(Option<CancellationToken>),
    /// 在操作持有运行器期间被关闭：操作已被取消，它的租约丢弃运行器，而不是归还。
    Closing,
    /// 运行器已经不在了，会话记录、工具与钩子也随之不在。
    Closed,
}

impl State {
    /// 在这个非 `Idle` 的状态下，操作为什么拿不到运行器：另一个操作持有它，或会话已关闭。
    fn refusal(&self) -> SessionError {
        if self.is_closed() {
            SessionError::Closed
        } else {
            SessionError::Busy
        }
    }

    /// 会话是否已关闭，或在持有它的操作结束后关闭。
    fn is_closed(&self) -> bool {
        matches!(self, Self::Closing | Self::Closed)
    }
}

/// 由 [`Agent`](crate::Agent) 创建的一段长期存在的对话。它是句柄：克隆出来的是同一段对话，
/// 这样前端可以在一个任务中读取运行，在另一个任务中取消它或向它插话。状态锁只覆盖所有权的转移；
/// 宿主代码与异步工作都在不持有锁时运行。会话关闭后，
/// 每个需要对话的操作都返回 [`SessionError::Closed`]。
///
/// 记录无法再写入的会话，会在遇到这种情况的操作结束时自行关闭：写入失败或超时，
/// 或调用方在一条记录正发往存储时丢弃了运行，以致没人知道存储是否收到了它。存储保存着已记录的内容，
/// agent 从那里再次打开会话。
///
/// ```no_run
/// use zx_core::session::{Session, SessionError};
///
/// # async fn example(session: Session) -> Result<(), SessionError> {
/// let first = session.send("Inspect the logs.")?.wait().await;
/// let second = session.send("Summarize the findings.")?.wait().await;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    // 运行持有运行器期间，队列与工具集确实与运行器共享。
    queues: Arc<InputQueues>,
    active_tools: Arc<ActiveTools>,
    approvals: Arc<ApprovalGate>,
    tool_names: Vec<String>,
    cwd: PathBuf,
    id: String,
}

impl Session {
    /// 记录在 `transcript` 中、以 `config` 运行的对话。
    pub(crate) fn new(config: RunnerConfig, transcript: Transcript) -> Self {
        let runner = Runner::new(config, transcript);
        let config = runner.config();
        Self {
            shared: Arc::new(Shared {
                queues: config.queues.clone(),
                active_tools: config.active_tools.clone(),
                approvals: runner.approvals().clone(),
                tool_names: config.tools.names().map(str::to_string).collect(),
                cwd: config.cwd.clone(),
                id: runner.transcript().header().id.clone(),
                state: Mutex::new(State::Idle(Box::new(runner))),
            }),
        }
    }

    /// 会话的 ID，与头部记录的一致。
    pub fn id(&self) -> &str {
        &self.shared.id
    }

    /// 会话的工具与钩子工作的目录：创建会话时所在的目录。
    pub fn cwd(&self) -> &Path {
        &self.shared.cwd
    }

    /// 以 `input` 开始一次运行：人的文本，或来自扩展的消息（pi: 空闲时带 `triggerTurn` 的
    /// `sendMessage`），如果宿主有占位就带上（[`PendingInput::held`]），占位在会话记录了输入之后、
    /// 或运行没有记录它就结束时结束。这里只占用对话；返回的 [`Run`] 在被读取时发出请求。
    /// 重叠时返回 Busy。
    ///
    /// 在输入钩子（[`Hook::on_input`](crate::hooks::Hook::on_input)）
    /// 运行期间被取消的运行不记录输入：如果不经它们改写就记录，输入会按原样到达模型。
    /// 没有输入钩子时，输入在运行察觉取消之前就已记录。
    pub fn send(&self, input: impl Into<PendingInput>) -> Result<Run, SessionError> {
        // 转换是宿主代码：它在租用对话之前运行。
        self.start(Start::Message(input.into()))
    }

    /// 不带新输入地开始一次运行：模型回答对话现在的样子。在恢复了中断的调用之后，
    /// 才决定有没有需要回答的内容：
    ///
    /// - 对话以输入或工具结果结尾：模型回答它，例如崩溃之后留下了需要恢复的结果；
    /// - 对话以失败或被取消的回答结尾（它们的调用从未运行）：末尾的这些回答都用 `context_edit` 省略，
    ///   与重试时一样，模型重新回答；
    /// - 对话以完成的回答结尾：排队的插话（没有时用后续消息）成为下一条输入；什么都没排队时，
    ///   运行以错误结束、不发出请求，与空对话时一样。
    ///
    /// 重叠时返回 Busy。宿主用 [`finished_answer`](Self::finished_answer) 事先分辨最后一种。
    pub fn continue_run(&self) -> Result<Run, SessionError> {
        self.start(Start::Continue)
    }

    /// 对话以完成的回答结尾时的那个回答，续写的各部分已拼接；否则为 `None`，这时
    /// [`continue_run`](Self::continue_run) 有需要回答的内容，空对话除外。崩溃之后重新打开会话的宿主由此知道，
    /// 上一次运行是停在了中途，还是写完了回答、只差送出。有运行时返回 Busy。
    pub fn finished_answer(&self) -> Result<Option<String>, SessionError> {
        let mut lease = self.lease(None)?;
        Ok(lease.runner().finished_answer())
    }

    fn start(&self, start: Start) -> Result<Run, SessionError> {
        let (mut lease, link, receiver) = self.begin()?;
        Ok(Run::new(link.id.clone(), receiver, async move {
            lease.runner().run(start, &link).await
        }))
    }

    /// 不执行任务或工具，只摘要对话中旧的前缀，作为一次独立的运行，与提示一样独占对话的租约。
    /// 重叠时返回 Busy；没有符合条件的旧前缀时给出无操作的报告。
    /// 被取消或丢弃的运行不会让未完成的摘要进入上下文。
    pub fn compact(&self) -> Result<Run<compaction::Report>, SessionError> {
        let (mut lease, link, receiver) = self.begin()?;
        Ok(Run::new(link.id.clone(), receiver, async move {
            lease.runner().compact(&link).await
        }))
    }

    /// 为一次运行占用对话：它的租约、把运行与读取方连起来的东西，以及供读取方使用的事件接收端。
    fn begin(&self) -> Result<(Lease, RunLink, mpsc::Receiver<Event>), SessionError> {
        let cancel = CancellationToken::new();
        let lease = self.lease(Some(cancel.clone()))?;
        let (sender, receiver) = mpsc::channel(EVENT_BUFFER);
        let link = RunLink {
            id: uuid::Uuid::new_v4().to_string(),
            cancel,
            sender,
        };
        Ok((lease, link, receiver))
    }

    /// 对话的队列：用人的输入或扩展的消息插话、或追加后续消息（`steer`、`follow_up`），
    /// 在运行期间记录扩展状态（`append_custom_entry`），
    /// 以及选择每次请求取多少条排队消息（`set_mode`）。克隆是同一组队列的句柄，
    /// 供前端中只负责往队列里放内容的部分使用。
    pub fn queues(&self) -> &Arc<InputQueues> {
        &self.shared.queues
    }

    /// 会话工具的名字，按请求声明它们的顺序；[`active_tools`](Self::active_tools)
    /// 选择请求提供其中哪些。
    pub fn tool_names(&self) -> &[String] {
        &self.shared.tool_names
    }

    /// 下一次请求提供的工具，与正在运行的循环及钩子共享（pi: `setActiveTools`）。
    /// 修改对下一次请求生效，运行期间也一样。
    pub fn active_tools(&self) -> &ActiveTools {
        &self.shared.active_tools
    }

    /// 空闲时在会话中记录扩展的状态（pi: `appendEntry`）；运行期间，
    /// 钩子改用 `queues().append_custom_entry`。返回条目的 ID。有运行时返回 Busy；
    /// 写入失败返回 WriteFailed。
    pub async fn append_custom_entry(&self, custom_type: CustomType, data: Value) -> Result<String, SessionError> {
        self.append_idle(async |runner| runner.transcript_mut().append_custom_entry(custom_type, data).await)
            .await
    }

    /// 空闲时记录一条来自扩展的消息，不启动运行（pi: 空闲时的 `sendMessage`）：
    /// 模型在下一条提示时看到它。中断的运行留下的、没有结果的调用先得到结果（与运行开始时一样），
    /// 这样消息不会插在调用与其结果之间。返回条目的 ID。有运行时返回 Busy；
    /// 写入失败返回 WriteFailed。
    pub async fn append_custom_message(&self, message: CustomMessage) -> Result<String, SessionError> {
        self.append_idle(async |runner| {
            runner.recover_interrupted_calls().await?;
            runner.transcript_mut().append_custom_message(message).await
        })
        .await
    }

    /// 空闲时给会话命名（pi: `setSessionName`）：列表显示名称而不是第一条提示，模型从不看到它。
    /// 以最近的名称为准，无论在哪条分支上给出；用 `with_transcript` 调用 [`Transcript::name`]
    /// 读取。返回条目的 ID。有运行时返回 Busy；写入失败返回 WriteFailed。
    pub async fn set_name(&self, name: TranscriptName) -> Result<String, SessionError> {
        self.append_idle(async |runner| runner.transcript_mut().append_name(name).await)
            .await
    }

    /// 空闲时用 `append` 写入，像运行一样租用对话；返回它写入的记录的 ID。有运行时返回 Busy；
    /// 写入失败返回 WriteFailed。
    async fn append_idle(
        &self,
        append: impl AsyncFnOnce(&mut Runner) -> anyhow::Result<String>,
    ) -> Result<String, SessionError> {
        let mut lease = self.lease(None)?;
        append(lease.runner())
            .await
            .map_err(|error| SessionError::WriteFailed(format!("{error:#}")))
    }

    /// 取出 `queues().steer` 与 `follow_up` 排入、但没有运行取用的输入，各带其占位：先是插话，
    /// 再是后续消息，各自最早的在前。运行在每一步结束时查看输入，
    /// 所以在运行结束时排入的输入会等待下一次运行；自己启动运行的宿主在运行结束时调用这个方法，
    /// 并发送拿到的内容（[`PendingInput::into_input`]）。运行或摘要期间返回 Busy，
    /// 因为它们的循环仍可能取走输入。
    pub fn take_queued(&self) -> Result<Vec<PendingInput>, SessionError> {
        // 持有状态锁，使运行不能在检查与取出之间开始；占位在锁内交出，而不是丢弃。
        self.idle(|_| self.shared.queues.take_all())
    }

    /// 取消进行中的运行或摘要；它的 [`Run`] 随后以取消的结果结束。没有时返回 false：空闲、已关闭，
    /// 或正在进行空闲时读写会话的短操作（`with_transcript`、`append_custom_entry`、
    /// `append_custom_message`、`set_name`）。
    pub fn cancel(&self) -> bool {
        let cancel = match &*lock(&self.shared.state) {
            State::Leased(Some(cancel)) => cancel.clone(),
            State::Idle(_) | State::Leased(None) | State::Closing | State::Closed => return false,
        };
        // 唤醒等待中的 future 可能调用宿主提供的 waker；在不持有锁时进行。
        cancel.cancel();
        true
    }

    /// 这个会话是否已关闭，或在被取消的操作结束后立即关闭：agent 关闭了它，
    /// 或者因为记录无法再写入而自行关闭。关闭的句柄一直保持关闭；
    /// [`Agent::open_session`](crate::Agent::open_session) 会再给出这个会话。
    pub fn is_closed(&self) -> bool {
        lock(&self.shared.state).is_closed()
    }

    /// 关闭对话：取消进行中的操作（如果有），放开会话记录、工具与钩子；空闲时立即放开，
    /// 否则在被取消的操作结束时放开。已经关闭时返回 false。
    pub(crate) fn close(&self) -> bool {
        let previous = {
            let mut state = lock(&self.shared.state);
            let next = match &*state {
                State::Idle(_) => State::Closed,
                State::Leased(_) => State::Closing,
                State::Closing | State::Closed => return false,
            };
            std::mem::replace(&mut *state, next)
        };
        match previous {
            State::Leased(Some(cancel)) => cancel.cancel(),
            // 运行器在这里丢弃，不持有状态锁：关闭存储、丢弃工具与钩子都是宿主代码。
            State::Idle(_) | State::Leased(None) | State::Closing | State::Closed => {}
        }
        true
    }

    /// 回答审批请求 `approval_id`（由进行中运行的 `approval_requested` 事件发布）：允许这一次调用、
    /// 在会话剩余时间内允许完全相同的调用，或者拒绝并给出模型会听到的原因。运行立即继续。
    /// 没有这样的请求在等待时返回 UnknownApproval，所以迟到的回答永远不会送到另一个调用。
    pub fn resolve_approval(&self, approval_id: &str, decision: ApprovalDecision) -> Result<(), SessionError> {
        if self.shared.approvals.resolve(approval_id, decision) {
            Ok(())
        } else {
            Err(SessionError::UnknownApproval)
        }
    }

    /// 空闲时一起切换 provider 与模型，这样没有请求会看到不匹配的一对：
    /// `provider` 是宿主配置好的（包括认证与传输上限），`model` 是之后的提示传给它的 ID。
    /// ID 为空时返回 InvalidModel，provider 没有名字时返回 InvalidProvider，与创建 agent 时一样；
    /// 有运行时返回 Busy。历史、工具、钩子、上限与完全相同调用的审批授权都保留。不发出请求，
    /// 也不记录任何东西：会话把每次请求的模型保存在该请求的配置中，在发出请求时写入。
    pub fn set_model(&self, provider: Arc<dyn Provider>, model: impl Into<String>) -> Result<(), SessionError> {
        let model = model.into();
        if model.trim().is_empty() {
            return Err(SessionError::InvalidModel);
        }
        if provider.name().trim().is_empty() {
            return Err(SessionError::InvalidProvider);
        }
        let replaced = self.idle(|runner| runner.replace_model(provider, model))?;
        // 自定义 provider 的析构函数也是宿主代码：被替换的 provider 在这里丢弃，不持有状态锁，
        // 与上面被拒绝的那个一样。
        drop(replaced);
        Ok(())
    }

    /// 之后的任务请求传给 provider 的模型 ID，空闲时读取：除非 [`Session::set_model`] 改过，
    /// 否则是 agent 的。有运行时返回 Busy。钩子仍可能为某次请求选择别的模型。
    pub fn model(&self) -> Result<String, SessionError> {
        self.idle(|runner| runner.config().model.clone())
    }

    /// 之后的任务请求的推理强度，空闲时读取；`None` 时沿用服务器的默认值。有运行时返回 Busy。
    pub fn reasoning(&self) -> Result<Option<Reasoning>, SessionError> {
        self.idle(|runner| runner.config().reasoning)
    }

    /// 空闲时修改之后任务请求的推理强度；`None` 时沿用服务器的默认值。有运行时返回 Busy。
    /// 修改随下一次请求记录（`request_config`）；现在不发出请求。
    pub fn set_reasoning(&self, reasoning: Option<Reasoning>) -> Result<(), SessionError> {
        self.idle(|runner| runner.set_reasoning(reasoning))
    }

    /// 空闲时把对话移到会话树的另一个位置（pi: `navigateTree`）：下一次运行在 `entry_id` 之后继续，
    /// 为 `None` 时在第一个条目之前，在那里开一条新分支。离开的分支上的条目留在会话中；
    /// 如果某个回答的工具调用的结果在那条分支上，在这个回答之后的运行会把这些调用记录为被中断，
    /// 与崩溃之后一样：在那里开始过的调用报告为已开始、结果未知，因为回退撤销不了它做过的事，
    /// 其余的报告为未执行。下一次追加之前什么都不写入，
    /// 所以从存储再次打开的会话会从它的记录末尾继续。有运行时返回 Busy；
    /// ID 不在会话中时返回 EntryNotFound，位置不变。
    pub fn branch(&self, entry_id: Option<&str>) -> Result<(), SessionError> {
        self.idle(|runner| {
            // 会话记录唯一的错误是未知的 ID，即这个变体所指的。
            runner
                .transcript_mut()
                .branch(entry_id)
                .map_err(|_| SessionError::EntryNotFound)
        })?
    }

    /// 空闲时读取会话，例如列出它的条目或找到当前位置。`f` 在像运行一样租用对话时运行：它返回之前，
    /// 其他调用都得到 Busy，宿主代码运行期间不持有任何锁。有运行时返回 Busy。
    pub fn with_transcript<T>(&self, f: impl FnOnce(&Transcript) -> T) -> Result<T, SessionError> {
        let mut lease = self.lease(None)?;
        Ok(f(lease.runner().transcript()))
    }

    /// 空闲时在持有状态锁的情况下对运行器执行 `f`；有运行时返回 Busy，会话已关闭时返回 Closed。
    /// 只用于快速修改内核自己的状态：`f` 不能调用宿主代码，它返回的东西在释放锁之后才丢弃，
    /// 所以它可以交回一个宿主对象（例如被替换的 provider）在那里丢弃。被拒绝时，
    /// `f` 也在不持有锁时丢弃。
    fn idle<T>(&self, f: impl FnOnce(&mut Runner) -> T) -> Result<T, SessionError> {
        let mut state = lock(&self.shared.state);
        let State::Idle(runner) = &mut *state else {
            let refusal = state.refusal();
            drop(state);
            drop(f);
            return Err(refusal);
        };
        Ok(f(runner))
    }

    /// 为一个操作取得运行器，如果操作是运行或摘要，由 `cancel` 取消它；另一个操作持有时返回 Busy，
    /// 会话关闭后返回 Closed。
    fn lease(&self, cancel: Option<CancellationToken>) -> Result<Lease, SessionError> {
        let mut state = lock(&self.shared.state);
        match std::mem::replace(&mut *state, State::Leased(cancel.clone())) {
            State::Idle(runner) => Ok(Lease {
                shared: Arc::clone(&self.shared),
                runner: Some(runner),
                cancel,
            }),
            other @ (State::Leased(_) | State::Closing | State::Closed) => {
                let refusal = other.refusal();
                *state = other;
                Err(refusal)
            }
        }
    }
}

/// 一个操作对运行器的租约。它持有对话的一份所有权，所以运行可以比启动它的句柄活得久。
///
/// 即使操作的调用方消失，`Drop` 也会恢复运行的所有权。用 `Option` 让运行器恰好移回一次；
/// 在 `Drop` 之前它一直是 `Some`。
struct Lease {
    shared: Arc<Shared>,
    runner: Option<Box<Runner>>,
    cancel: Option<CancellationToken>,
}

impl Lease {
    fn runner(&mut self) -> &mut Runner {
        self.runner
            .as_deref_mut()
            .expect("an active lease owns its Runner until Drop")
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // 不论运行结束还是被丢弃：它的工具与钩子留在后台的工作由此得知不必再做。
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
        let runner = self
            .runner
            .take()
            .expect("an active lease returns its Runner exactly once");
        // 与存储不再一致的会话无法再记录条目。关闭它，
        // agent 就能从保存着已记录内容的存储中再次打开它。
        let unwritable = runner.transcript().lost_its_store();
        let mut state = lock(&self.shared.state);
        let released = match &*state {
            State::Leased(_) if !unwritable => {
                *state = State::Idle(runner);
                None
            }
            // 无法写入，或在此期间被关闭：运行器被丢弃而不是归还。
            // 租约存在期间只有 `close` 会改变状态（改为 `Closing`），
            // 所以这里不会出现 `Idle` 与 `Closed`；对它们来说关闭也是安全的结局。
            State::Leased(_) | State::Closing | State::Idle(_) | State::Closed => {
                *state = State::Closed;
                Some(runner)
            }
        };
        drop(state);
        // 不持有状态锁：关闭存储、丢弃工具与钩子都是宿主代码。
        drop(released);
    }
}
