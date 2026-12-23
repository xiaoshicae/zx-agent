//! 一个对话：它的会话、运行与审批卡片，归一个任务所有。
//!
//! worker 在有运行名额时打开会话，没有输入超过空闲时间后释放会话，然后请路由结束这个对话；
//! 若已有消息正在路上，就重新打开会话，因此不会有两个任务同时持有同一个会话文件。
//!
//! worker 决定回答哪些消息（规则见 [`Server`](super::Server)）；其余的记进会话，
//! 作为下一次回答的上下文。
//!
//! - `input`：有界的消息接纳，以及记录听到的上下文
//! - `turn`：下一次运行回答什么：人的消息，或者同伴的一条，以及同伴往来的上限
//! - `commands`：`/cancel`、`/new` 与 `/compact`
//! - `cards`：审批卡片，从发出到关闭

mod cards;
mod commands;
mod input;
mod turn;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{AcquireError, OwnedSemaphorePermit, TryAcquireError, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zx_core::session::SessionError;
use zx_core::transcript::CustomMessage;

use self::cards::Card;
pub(super) use self::commands::Command;
use self::turn::Turn;
use super::admission::{InputBudget, InputPermit};
use super::outlet::{Finished, Opened, Outlet, Status};
use super::peers::Asker;
use super::progress::RunUpdate;
use super::received::Receipt;
use super::render::{Ending, ending_of};
use super::talk::Asked;
use super::{ServerEvent, SessionKey, Shared};
use crate::{Addressee, ApprovalId, Choice, ImChannel, ImageRef, MessageRef, SenderKind, UserId};

/// 等待 worker 处理的运行更新；为什么很少有更新需要等待，见
/// [`RunEvents`](super::progress::RunEvents)。
const UPDATE_CAPACITY: usize = 16;

/// 路由转交给对话的一条消息。
pub(super) struct Incoming {
    /// 消息发在哪里，用于确认。
    pub(super) message: MessageRef,
    pub(super) sender: UserId,
    pub(super) sender_kind: SenderKind,
    /// 机器人发的消息中，只有同伴 @ 了本机器人的才算发给它。
    pub(super) addressee: Addressee,
    pub(super) text: String,
    /// 附带的图片，只在机器人回答时才下载。
    pub(super) images: Vec<ImageRef>,
    pub(super) permit: Option<InputPermit>,
    /// 它在 backlog 中的位置，处理完之前一直随消息保留。
    pub(super) receipt: Receipt,
}

pub(super) enum WorkerInput {
    /// 装箱：一条消息比一次点击大得多。
    Message(Box<Incoming>),
    Decision {
        user: UserId,
        approval: ApprovalId,
        choice: Choice,
    },
}

/// 由不持有会话的空闲 worker 发出。
pub(super) struct Retire {
    pub(super) key: SessionKey,
    /// worker 已收下的输入数；路由只在此后没有再发输入时才结束它。
    pub(super) received: u64,
}

pub(super) struct WorkerSetup {
    pub(super) key: SessionKey,
    pub(super) channel: Arc<dyn ImChannel>,
    pub(super) shared: Arc<Shared>,
    pub(super) inbox: mpsc::Receiver<WorkerInput>,
    pub(super) budget: Arc<InputBudget>,
    pub(super) retire_to: mpsc::Sender<Retire>,
    pub(super) stop: CancellationToken,
}

/// 运行一个对话，直到路由丢弃它的收件箱。
///
/// 停机会取消进行中的运行，其状态消息随即说明这一点（[`Replies::stopped`]）。
/// 服务器停机后输入不再运行，也不写入会话：worker 把收件箱读到底，所有没处理的消息都留在 backlog
/// 里，等下次启动。
pub(super) async fn run(setup: WorkerSetup) {
    let mut worker = Worker::new(setup);
    loop {
        if worker.lifecycle == Lifecycle::Draining && matches!(worker.phase, Phase::Idle { .. }) {
            break;
        }
        tokio::select! {
            // 先处理更新：在发出它们的运行结束之前，卡片已登记、已关闭，
            // 运行接着往下做之前的回答也已发出。
            biased;
            Some(update) = worker.updated.recv() => worker.update(update).await,
            () = worker.stop.cancelled(), if !worker.lifecycle.closing() => {
                worker.lifecycle = Lifecycle::Stopping;
                // 等待名额的输入不会运行。运行经它的 token 停止，照常结束。
                worker.stop_waiting();
            }
            input = worker.inbox.recv(), if worker.lifecycle.inbox_open() => match input {
                Some(input) => {
                    worker.received += 1;
                    if worker.lifecycle == Lifecycle::Retiring {
                        worker.lifecycle = Lifecycle::Serving;
                    }
                    // 服务器停机期间到达的输入不运行：消息留在 backlog 里，
                    // 点击会发现它的审批已因停机结束。
                    if !worker.lifecycle.closing() {
                        worker.input(input).await;
                    }
                }
                // 路由结束了这个对话，或服务器正在停机。
                None => worker.lifecycle = Lifecycle::Draining,
            },
            // 正在收尾的对话等收件箱关闭，而不是等空闲时间。
            step = step(&mut worker.phase, worker.out.shared.idle, worker.lifecycle) => match step {
                Step::Slot(slot, waiting) => worker.slot(slot, waiting).await,
                Step::Ended(ended, running) => worker.ended(ended, *running).await,
                Step::Idle => worker.retire().await,
            },
        }
    }
}

/// 在路由与服务器看来，对话处在生命周期的哪个阶段。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// 输入照常运行；空闲时间过后释放会话。
    Serving,
    /// 空闲，会话已释放并已告知路由；再有输入时恢复服务。
    Retiring,
    /// 服务器正在停机：收件箱仍开着，但拒绝输入。
    Stopping,
    /// 收件箱已关闭；运行结束后 worker 随即结束。
    Draining,
}

impl Lifecycle {
    /// 输入不运行：服务器正在停机，或路由结束了这个对话。
    fn closing(self) -> bool {
        matches!(self, Self::Stopping | Self::Draining)
    }

    /// 收件箱还可能送来输入。
    fn inbox_open(self) -> bool {
        self != Self::Draining
    }

    /// 不再等待空闲时间。
    fn ending(self) -> bool {
        self != Self::Serving
    }
}

type Slot = Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send>>;

enum Phase {
    /// 没有运行，也没有等待的输入；会话持有到空闲时间结束，或已释放。
    Idle {
        since: Instant,
        open: Option<Opened>,
    },
    Waiting(Waiting),
    Running(Running),
}

/// 输入在等运行名额。没有提问时，名额只用来打开会话、记下听到的内容。
struct Waiting {
    /// 保留对话在名额队列中的位置。
    slot: Slot,
    asked: Vec<Asked>,
    open: Option<Opened>,
    /// 提问的那条消息；第一次建会话时读线程读到它为止。
    mention: Option<MessageRef>,
}

/// 一次提问或 `/compact` 在自己的任务里运行，占用一个运行名额。
struct Running {
    task: JoinHandle<Result<Finished, SessionError>>,
    slot: OwnedSemaphorePermit,
    /// 表示工作仍在进行的消息，之后被回答替换。
    status: Status,
    open: Opened,
    after: AfterRun,
    /// 运行回答的是同伴的提问时，提问的同伴：回答要 @ 它。
    asker: Option<Asker>,
    /// 这次运行不接收、接下来运行的提问，方式由 `after` 决定：同伴的消息，以及 `/cancel` 或 `/new`
    /// 停止运行之后的提问。
    asked: Vec<Asked>,
    /// 工作开始的时间，用于这次运行的记录。
    started: Instant,
}

/// 运行结束后接着做什么，由运行期间的输入决定。
#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterRun {
    /// 运行期间的提问接下来在同一个会话里运行。
    Continue,
    /// `/new` 取消了运行：运行期间的提问在新会话里运行。
    Renew,
    /// `/cancel` 取消了运行，或在运行结束时到达：插进运行的消息被丢弃，
    /// 取消之后的提问接下来在同一个会话里运行。
    Cancel,
}

impl Phase {
    /// 从现在起空闲，会话持有或已释放。
    fn idle(open: Option<Opened>) -> Self {
        Self::Idle {
            since: Instant::now(),
            open,
        }
    }

    /// 取出当前阶段，原处留下空闲且没有会话的对话；接下来是什么由调用方设置。
    fn take(&mut self) -> Self {
        std::mem::replace(self, Self::idle(None))
    }
}

enum Step {
    /// 等待中的输入拿到了运行名额，或名额已关闭。
    Slot(Result<OwnedSemaphorePermit, AcquireError>, Waiting),
    /// 工作结束了：结果如何，或它为什么没有给出结果。装箱：运行持有的比等待名额时多得多。
    Ended(Result<Finished, String>, Box<Running>),
    Idle,
}

/// 当前阶段在等什么。这些 future 完成之前一直留在 `phase` 里，
/// 所以被另一个分支打断的步骤不会丢东西；等待的阶段随后随步骤一起取出，对话处于空闲且没有会话，
/// 直到该步骤的处理代码设置接下来的阶段。对话的 `lifecycle` 进入结束阶段后，不再等待空闲时间。
async fn step(phase: &mut Phase, idle: Duration, lifecycle: Lifecycle) -> Step {
    match phase {
        Phase::Idle { since, .. } => {
            match since.checked_add(idle) {
                Some(deadline) if !lifecycle.ending() => tokio::time::sleep_until(deadline).await,
                // 已在结束，或空闲时间长得无法安排：没有要等的。
                _ => std::future::pending::<()>().await,
            }
            Step::Idle
        }
        Phase::Waiting(waiting) => {
            let slot = waiting.slot.as_mut().await;
            let Phase::Waiting(waiting) = phase.take() else {
                unreachable!("the phase that waited for the slot is still there");
            };
            Step::Slot(slot, waiting)
        }
        Phase::Running(running) => {
            let ended = match (&mut running.task).await {
                // 会话拒绝了这次工作：只有这个 worker 向它提问，且一次一个运行，所以不会是因为忙。
                Ok(ended) => ended.map_err(|error| error.to_string()),
                // 工作 panic 了。
                Err(error) => Err(error.to_string()),
            };
            let Phase::Running(running) = phase.take() else {
                unreachable!("the phase that ran the work is still there");
            };
            Step::Ended(ended, Box::new(running))
        }
    }
}

/// 对话为什么没有可用于运行或记录的会话。
enum OpenFailure {
    /// 停机结束了等待：提问与听到的内容留在 backlog 里。
    Stopped,
    /// 会话打不开，原因如下。
    Failed(String),
}

struct Worker {
    out: Outlet,
    inbox: mpsc::Receiver<WorkerInput>,
    budget: Arc<InputBudget>,
    /// 从收件箱取出的输入数，用于 [`Retire::received`]。
    received: u64,
    retire_to: mpsc::Sender<Retire>,
    stop: CancellationToken,
    updates: mpsc::Sender<RunUpdate>,
    updated: mpsc::Receiver<RunUpdate>,
    lifecycle: Lifecycle,
    phase: Phase,
    cards: Vec<Card>,
    /// 机器人最近接下其消息的人，前提是此后没有别人说话，同伴不算：这个人的下一条消息即使不 @
    /// 也是发给机器人的。
    answering: Option<UserId>,
    /// 没有回答、也还没写进会话的消息，运行期间由运行代为持有。
    heard: Vec<Heard>,
}

/// 有人说了而机器人不回答的话，直到会话记下它。
struct Heard {
    message: CustomMessage,
    /// 它占用的预算份额与回执，记下后一并释放。
    hold: (InputPermit, Receipt),
}

impl Worker {
    fn new(setup: WorkerSetup) -> Self {
        let WorkerSetup {
            key,
            channel,
            shared,
            inbox,
            budget,
            retire_to,
            stop,
        } = setup;
        let (updates, updated) = mpsc::channel(UPDATE_CAPACITY);
        Self {
            out: Outlet {
                to: key.destination(),
                key,
                channel,
                shared,
            },
            inbox,
            budget,
            received: 0,
            retire_to,
            stop,
            updates,
            updated,
            lifecycle: Lifecycle::Serving,
            phase: Phase::idle(None),
            cards: Vec::new(),
            answering: None,
            heard: Vec::new(),
        }
    }

    /// 有空闲的运行名额时，运行 `asked` 里的提问；没有提问时只记下听到的内容。
    /// 打开会话要设置它运行所需的东西，这只有拿到名额才允许。`mention` 是提问的那条消息，
    /// 第一次建会话时读线程读到它为止。
    async fn begin(&mut self, open: Option<Opened>, asked: Vec<Asked>, mention: Option<MessageRef>) {
        match Arc::clone(&self.out.shared.run_slots).try_acquire_owned() {
            Ok(slot) => self.open_and_start(open, asked, slot, mention.as_ref()).await,
            Err(TryAcquireError::NoPermits) => {
                let answers_wait = !asked.is_empty();
                self.phase = Phase::Waiting(Waiting {
                    slot: Box::pin(Arc::clone(&self.out.shared.run_slots).acquire_owned()),
                    asked,
                    open,
                    mention,
                });
                if answers_wait {
                    self.out.post(self.out.replies().queued.clone()).await;
                }
            }
            Err(TryAcquireError::Closed) => self.slots_closed(open),
        }
    }

    /// 除非 `open` 已持有会话，否则打开会话，把听到的内容写进去，再在其中运行 `asked` 里的提问；
    /// 没有提问，或当天用量已用完时，名额只用于记录，随即释放。
    async fn open_and_start(
        &mut self,
        open: Option<Opened>,
        asked: Vec<Asked>,
        slot: OwnedSemaphorePermit,
        mention: Option<&MessageRef>,
    ) {
        // 当天用量用完后，提问被丢弃，与 `/cancel` 之后一样；听到的内容仍会写入。
        let asked = if !asked.is_empty() && self.out.daily_limit_refuses().await {
            if self.heard.is_empty() {
                self.phase = Phase::idle(open);
                return;
            }
            Vec::new()
        } else {
            asked
        };
        let open = match self.opened(open, mention).await {
            Ok(open) => open,
            Err(OpenFailure::Stopped) => return,
            // 没有人提问，所以只告诉运维人员。
            Err(OpenFailure::Failed(error)) if asked.is_empty() => {
                self.out.failed(format!(
                    "cannot open the session; {} message(s) not recorded: {error}",
                    self.heard.len()
                ));
                self.heard.clear();
                return;
            }
            Err(OpenFailure::Failed(error)) => return self.out.cannot_open(&error).await,
        };
        let Some(Turn { prompt, asker, later }) = Turn::next(&self.out, &open.session, asked).await else {
            self.phase = Phase::idle(Some(open));
            return;
        };
        let run = self.out.run(&open.session, prompt, &self.updates, self.stop.clone());
        self.start(open, slot, run, asker, later).await;
    }

    /// 写入了听到的内容的对话会话；若 `open` 仍持有它则不重新打开。打开要等多久，取决于它等的东西：
    /// 平台的调用（每次都有上限）与会话的设置。
    async fn opened(&mut self, open: Option<Opened>, mention: Option<&MessageRef>) -> Result<Opened, OpenFailure> {
        let open = match open.filter(Opened::still_open) {
            Some(open) => open,
            None => tokio::select! {
                () = self.stop.cancelled() => return Err(OpenFailure::Stopped),
                opened = self.out.open(mention) => opened.map_err(OpenFailure::Failed)?,
            },
        };
        self.record_in(&open.session).await;
        Ok(open)
    }

    /// 发出工作已开始的消息，然后在单独的任务里做 `work`（一次提问的运行或 `/compact`），
    /// 该任务持有会话与运行名额直到结束。`asker` 是在等它的回答的同伴，`asked` 在它之后运行。
    async fn start(
        &mut self,
        open: Opened,
        slot: OwnedSemaphorePermit,
        work: impl Future<Output = Result<Finished, SessionError>> + Send + 'static,
        asker: Option<Asker>,
        asked: Vec<Asked>,
    ) {
        let status = self.out.post_status().await;
        self.phase = Phase::Running(Running {
            task: tokio::spawn(work),
            slot,
            status,
            open,
            after: AfterRun::Continue,
            asker,
            asked,
            started: Instant::now(),
        });
    }

    async fn update(&mut self, update: RunUpdate) {
        match update {
            RunUpdate::Approval(update) => self.approval(update).await,
            RunUpdate::Answered(answer) => self.answered(answer).await,
        }
    }

    /// 用 `answer` 替换状态消息：它是模型在运行转去处理插话之前完成的回答；
    /// 然后为接下来的工作发一条新的状态消息。提问的同伴等的是运行结束时的回答，这里不 @ 它。
    async fn answered(&mut self, answer: String) {
        // 更新在发出它的运行结束之前就会读到，所以运行仍在继续。
        let Phase::Running(running) = &mut self.phase else {
            return;
        };
        let status = std::mem::replace(&mut running.status, Status::Missing);
        self.out.end(Ending::Answer(answer), status, None).await;
        running.status = self.out.post_status().await;
    }

    /// `waiting` 拿到运行名额后接着处理它保存的内容：运行提问，或记下听到的内容。
    async fn slot(&mut self, slot: Result<OwnedSemaphorePermit, AcquireError>, waiting: Waiting) {
        let Waiting {
            asked, open, mention, ..
        } = waiting;
        match slot {
            Ok(slot) => self.open_and_start(open, asked, slot, mention.as_ref()).await,
            Err(_) => self.slots_closed(open),
        }
    }

    /// 服务器从不关闭运行名额；万一关闭，提问会被丢弃，并告知运维人员。
    fn slots_closed(&mut self, open: Option<Opened>) {
        self.phase = Phase::idle(open);
        self.out.failed("the run slots are closed".into());
    }

    /// 发出 `running` 所做工作的回答，先把期间听到的内容写入，再运行运行结束时的提问。
    /// 工作先交出名额，让下一次运行像其他运行一样排队。`/new` 之后这些输入在新会话里运行，`/cancel`
    /// 之后被丢弃；服务器停机时它们与听到的内容一起留在 backlog 里。
    async fn ended(&mut self, ended: Result<Finished, String>, running: Running) {
        let Running {
            slot,
            status,
            open,
            after,
            asker,
            asked,
            started,
            ..
        } = running;
        drop(slot);
        if let Ok(finished) = &ended {
            self.out.spend(finished.usage()).await;
            // 超过 u64 毫秒（5 亿多年）时取最大值。
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let record = finished.record(&self.out.key, duration_ms);
            self.out.shared.sink.emit(&ServerEvent::Ran(record));
        }
        let cancelled = matches!(&ended, Ok(finished) if finished.cancelled());
        let ending = if cancelled && self.lifecycle.closing() {
            // 停机经 token 取消运行。停机前刚发的 `/cancel` 也以同样方式结束，得到同样的说明。
            Ending::Notice(self.out.replies().stopped.clone())
        } else {
            ending_of(ended, self.out.replies())
        };
        let asker = asker.filter(|asker| !asker.mentioned_in(&open.session));
        self.out
            .end(ending, status, asker.as_ref().map(|asker| &asker.user))
            .await;
        let (open, leftover) = self.leftover(open);
        if self.lifecycle.closing() {
            // 正在停机的服务器不再写入：没写入的提问或听到的内容留在 backlog 里，等下次启动。
            self.phase = Phase::idle(open);
            return;
        }
        let (open, leftover) = match after {
            AfterRun::Continue => (open, leftover),
            AfterRun::Renew => (self.out.start_over(open, &self.stop).await, leftover),
            AfterRun::Cancel => {
                // 取消到达之前运行已经自行结束，所以它的回答不说明取消做了什么。
                if !cancelled {
                    self.out.answer_cancel(leftover.len()).await;
                }
                // 丢弃它们即归还它们占用的预算份额。
                (open, Vec::new())
            }
        };
        // 运行不接收的提问，在它留下的内容之后运行。
        let asked: Vec<Asked> = leftover.into_iter().chain(asked).collect();
        if asked.is_empty() {
            self.phase = Phase::idle(open);
            self.record_heard().await;
        } else {
            // 为运行打开会话时，先写入听到的内容。
            self.begin(open, asked, None).await;
        }
    }

    /// 运行最后一次查看队列之后的提问，以及对话保留的会话：`open`；
    /// 若会话在对话不知情时被关闭（会话无法再写入记录时会自行关闭），则为空，随后放掉它。
    /// 已关闭的会话排队的消息已经确认过，所以收回来，在重新打开的会话里回答。
    fn leftover(&self, open: Opened) -> (Option<Opened>, Vec<Asked>) {
        match open.leftover() {
            Ok(asked) => (Some(open), asked),
            Err(SessionError::Closed) => {
                let asked = open.taken_back();
                self.let_go(open);
                (None, asked)
            }
            Err(error) => {
                self.out.failed(format!("cannot take the queued input: {error}"));
                (Some(open), Vec::new())
            }
        }
    }

    /// 从 Waiting 转为 Idle，保留会话：返回等待中的提问，对话不在等待时为空。
    fn stop_waiting(&mut self) -> Vec<Asked> {
        match self.phase.take() {
            Phase::Waiting(waiting) => {
                self.phase = Phase::idle(waiting.open);
                waiting.asked
            }
            other => {
                self.phase = other;
                Vec::new()
            }
        }
    }

    /// 释放会话并告知路由；除非有消息正在路上，路由会结束这个对话：对话退场，
    /// 若路由已不再读取则停机。
    async fn retire(&mut self) {
        self.release();
        let retire = Retire {
            key: self.out.key.clone(),
            received: self.received,
        };
        self.lifecycle = match self.retire_to.send(retire).await {
            Ok(()) => Lifecycle::Retiring,
            // 路由不再读取：服务器正在停机。
            Err(_) => Lifecycle::Stopping,
        };
    }

    /// 放掉空闲对话持有的会话（空闲时间已过或会话已关闭），并告知运维人员：下一条消息会再次打开它。
    fn release(&mut self) {
        if let Phase::Idle { open, .. } = &mut self.phase
            && let Some(opened) = open.take()
        {
            self.let_go(opened);
        }
    }

    /// 放掉 `open`（这会关闭会话），并告知运维人员：下一条消息会再次打开它。
    fn let_go(&self, open: Opened) {
        drop(open);
        self.out.shared.sink.emit(&ServerEvent::Released {
            key: self.out.key.clone(),
        });
    }
}
