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
//! - `resume`：接着做早先的进程没做完的工作
//! - `session`：服务期间持有的会话：打开、新建，以及在其中运行
//! - `reading`：从平台读取、给模型看的内容：之前说过的话、图片与发送人的名字
//! - `progress`：运行进行中告诉 worker 的内容：它的审批，以及它接着继续的回答
//! - `outlet`：对话往哪里发消息和报告
//! - `delivery`：工作的内容怎样送出：先存再发，发不出时再试
//! - `status`：说明工作进行到哪里的状态卡片
//! - `render`：工作怎样结束，以及结束时说什么

mod cards;
mod commands;
mod delivery;
mod input;
mod outlet;
mod progress;
mod reading;
mod render;
mod resume;
mod session;
mod status;
mod turn;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{AcquireError, OwnedSemaphorePermit, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zx_core::session::SessionError;
use zx_core::transcript::CustomMessage;

use self::cards::Card;
pub(super) use self::commands::Command;
pub(super) use self::outlet::Outlet;
use self::progress::RunUpdate;
use self::render::{Finished, ending_of};
use self::session::{Opened, Work};
use self::status::Steps;
use self::turn::Turn;
use super::admission::InputPermit;
use super::ongoing::{Ending, Ongoing};
use super::received::Receipt;
use super::talk::{Asked, Asker, NOTHING_NEW};
use super::trigger::Trigger;
use super::{ApprovalRecord, ServerEvent, SessionKey};
use crate::{ApprovalId, Choice, MessageRef, Received, UserId, WorkId};

/// 等待 worker 处理的运行更新；满了时运行等着。
const UPDATE_CAPACITY: usize = 16;

/// 路由转交给对话的一条消息。
pub(super) struct Incoming {
    /// 机器人发的消息中，只有同伴 @ 了本机器人的才算发给它。
    pub(super) message: Received,
    /// 写着命令的不占份额，所以没有。
    pub(super) permit: Option<InputPermit>,
    /// 它在 backlog 中的位置，处理完之前一直随消息保留。
    pub(super) receipt: Receipt,
}

pub(super) enum WorkerInput {
    /// 装箱：一条消息比其他输入大得多。
    Message(Box<Incoming>),
    /// 触发在这个对话里提问。它不是平台上的消息：不占份额，也不确认。
    Trigger { trigger: Box<Trigger>, receipt: Receipt },
    /// 早先的进程在这个对话里没做完的工作，总是第一条输入。
    Unfinished(Box<Ongoing>),
    Decision {
        user: UserId,
        approval: ApprovalId,
        choice: Choice,
    },
    /// 有人点了工作 `0` 的停止按钮。
    Stop(WorkId),
}

/// 由不持有会话的空闲 worker 发出。
pub(super) struct Retire {
    pub(super) key: SessionKey,
    /// worker 已收下的输入数；路由只在此后没有再发输入时才结束它。
    pub(super) received: u64,
}

/// 服务一个对话，直到路由丢弃它的收件箱或服务器停机。
///
/// 停机后不再开始运行：没处理的消息随 worker 一起丢弃，因而留在 backlog 里等下次启动。
/// 进行中的运行，连同正在发状态消息、即将开始的那次，经它的 token 取消，
/// 其状态消息随即说明这一点（[`Replies::stopped`](super::Replies::stopped)），下次启动接着做。
pub(super) async fn run(out: Outlet, inbox: mpsc::Receiver<WorkerInput>, retire_to: mpsc::Sender<Retire>) {
    let mut worker = Worker {
        out,
        inbox,
        left: CancellationToken::new(),
        received: 0,
        retire_to,
        phase: Phase::idle(None),
        asked: Vec::new(),
        heard: Vec::new(),
    };
    while let Some(input) = worker.next().await {
        worker.received += 1;
        worker.input(input).await;
    }
    worker.wind_up().await;
}

type Slot = Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send>>;

enum Phase {
    /// 没有运行，也没有等待的输入；会话持有到空闲时间结束，或已释放。
    Idle { since: Instant, open: Option<Opened> },
    /// 在等运行名额。没有提问时，名额只用来打开会话、记下听到的内容。
    Waiting {
        /// 保留对话在名额队列中的位置。
        slot: Slot,
        open: Option<Opened>,
    },
    /// 装箱：比其他阶段大得多。
    Running(Box<Running>),
}

/// 一项工作在自己的任务里进行，占用一个运行名额。
struct Running {
    task: JoinHandle<Result<Finished, SessionError>>,
    /// 工作进行中的更新；任务结束时随之结束。
    updates: mpsc::Receiver<RunUpdate>,
    slot: OwnedSemaphorePermit,
    /// 它在 backlog 中的记录，送出结果之前一直在那里。
    ongoing: Ongoing,
    /// 在等审批结果的卡片。
    cards: Vec<Card>,
    open: Opened,
    /// 取消这项工作，从它被派出起就有效：会话到工作的任务第一次运行时才开始它，
    /// 在那之前 `Session::cancel` 找不到要取消的。服务器停机时也随之取消。
    cancel: CancellationToken,
    after: AfterRun,
    /// 插进来、还没有得到回答的话是谁说的，有点名的就算他；没有插话时为 `None`。
    joined: Option<Asker>,
    /// 到目前为止走过的各步，显示在状态卡片上。
    steps: Steps,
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
    /// `/cancel` 取消了运行，或在运行结束时到达，并丢弃了在它之前提出、还没运行的 `dropped` 条输入；
    /// 取消之后的提问接下来在同一个会话里运行。
    Cancel { dropped: usize },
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

/// 进行中的工作的下一次进展。
enum Progress {
    Update(RunUpdate),
    /// 状态卡片落后了，可以更新。
    Redraw,
    /// 工作结束了：结果如何，或它为什么没有给出结果。
    Ended(Result<Finished, String>),
}

impl Running {
    /// 工作的下一次进展。被打断的等待不丢东西；结束之后不再等。
    async fn next(&mut self) -> Progress {
        let redraw_at = self.steps.redraw_at();
        let redraw = async {
            match redraw_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            // 更新到任务结束时才结束：全部处理完，才轮到任务的结果。
            update = self.updates.recv() => if let Some(update) = update {
                return Progress::Update(update);
            },
            () = redraw => return Progress::Redraw,
        }
        Progress::Ended(match (&mut self.task).await {
            // 会话拒绝了这次工作：只有这个 worker 向它提问，且一次一个运行，所以不会是因为忙。
            Ok(ended) => ended.map_err(|error| error.to_string()),
            // 工作 panic 了。
            Err(error) => Err(error.to_string()),
        })
    }

    /// `asker` 的消息是不是插进这次运行：只有人的。
    fn takes(&self, asker: &Asker) -> bool {
        self.after == AfterRun::Continue && asker.is_person()
    }

    /// 人的消息插进了运行，他是 `asker`：触发开始的运行从此有人在场，要审批的调用照常问人；从此有人在等的，补上状态卡片。
    async fn joined_by(&mut self, asker: Asker, out: &Outlet) {
        self.joined = Some(match self.joined.take() {
            Some(before) => before.joined_by(asker.clone()),
            None => asker.clone(),
        });
        let before = self.ongoing.asker.clone();
        self.ongoing.asker = before.clone().joined_by(asker);
        if self.ongoing.asker == before {
            return;
        }
        if !before.is_watching() && self.ongoing.asker.is_watching() {
            self.ongoing.status = out.post_status(&self.ongoing).await;
        }
        self.ongoing.amend(&out.shared).await;
    }

    /// 处理工作的 `update`。
    async fn update(&mut self, out: &Outlet, update: RunUpdate) {
        match update {
            RunUpdate::ApprovalRequested { id, card } => self.post_card(out, id, card).await,
            RunUpdate::ApprovalResolved {
                id,
                tool_call_id,
                tool,
                result,
                ended_ms,
            } => {
                let (approval_id, user) = match id {
                    Some(id) => self.close_card(out, &id, result).await,
                    // 没有询问任何人。
                    None => (None, None),
                };
                out.shared.sink.emit(&ServerEvent::Approval(ApprovalRecord {
                    key: out.key.clone(),
                    tool_call_id,
                    tool,
                    approval_id,
                    user,
                    result,
                    ended_ms,
                }));
            }
            RunUpdate::Step(step) => {
                self.steps.take(step);
                // 没点名的话，它动手做了才知道要回。
                if self.ongoing.asker == Asker::Unnamed && self.ongoing.status.is_none() {
                    self.ongoing.status = out.post_status(&self.ongoing).await;
                    self.ongoing.amend(&out.shared).await;
                }
            }
            RunUpdate::Answered(answer) if answer == NOTHING_NEW => {}
            // 收起状态卡片，再为接下来的工作发一张新的。提问的同伴等的是运行结束时的回答，这里不 @ 它。
            RunUpdate::Answered(answer) => {
                self.ongoing.unsent.push(Ending::Answer(answer));
                self.ongoing.amend(&out.shared).await;
                // 没送出的留在最后的回答之前，随它一起再送；卡片还在原处。
                if out.send_unsent(&mut self.ongoing, &self.steps).await {
                    out.close_status(&mut self.ongoing, &self.steps, true).await;
                    self.steps = Steps::none();
                    // 提问的人已经得到回答，接下来是给插话的人的。
                    if let Some(asker) = self.joined.take()
                        && self.ongoing.asker.is_person()
                    {
                        self.ongoing.asker = asker;
                    }
                    if self.ongoing.asker.is_watching() {
                        self.ongoing.status = out.post_status(&self.ongoing).await;
                    }
                }
                self.ongoing.amend(&out.shared).await;
            }
        }
    }
}

/// 当前阶段等到的事。
enum Step<'p> {
    /// 等待中的对话拿到了运行名额，连同它保留的会话。
    Slot(OwnedSemaphorePermit, Option<Opened>),
    /// 进行中的工作有更新。
    Update(&'p mut Running, RunUpdate),
    /// 进行中的工作的状态卡片可以更新了。
    Redraw(&'p mut Running),
    /// 进行中的工作结束了（[`Progress::Ended`]）；它还留在阶段里。
    Ended(Result<Finished, String>),
    Idle,
}

/// 当前阶段在等什么。这些 future 完成之前一直留在 `phase` 里，所以被另一个分支打断的步骤不会丢东西。
/// 拿到名额时，阶段随步骤一起取出：在处理代码设置接下来的阶段之前，对话处于空闲且没有会话。
async fn step(phase: &mut Phase, idle: Duration) -> Step<'_> {
    match phase {
        Phase::Idle { since, .. } => {
            match since.checked_add(idle) {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                // 空闲时间长得无法安排：没有要等的。
                None => std::future::pending::<()>().await,
            }
            Step::Idle
        }
        Phase::Waiting { slot, open } => {
            let slot = slot.as_mut().await.expect("the server never closes the run slots");
            let open = open.take();
            // 完成的等待不能再等一次：处理代码可能不设置接下来的阶段就返回。
            *phase = Phase::idle(None);
            Step::Slot(slot, open)
        }
        Phase::Running(running) => match running.next().await {
            Progress::Update(update) => Step::Update(running, update),
            Progress::Redraw => Step::Redraw(running),
            Progress::Ended(ended) => Step::Ended(ended),
        },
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
    /// 随 worker 结束取消：此后丢弃的消息没有处理（[`Receipt`]）。
    left: CancellationToken,
    /// 从收件箱取出的输入数，用于 [`Retire::received`]。
    received: u64,
    retire_to: mpsc::Sender<Retire>,
    phase: Phase,
    /// 还没有运行的提问：在等运行名额，或在等进行中的运行结束（同伴的消息，以及 `/cancel` 或 `/new`
    /// 停止运行之后的提问）。
    asked: Vec<Asked>,
    /// 没有回答、也还没写进会话的消息。
    heard: Vec<Heard>,
}

impl Drop for Worker {
    /// 手里剩下的没有处理：worker 收尾之后如此，它 panic 时也一样，那时插进运行的消息在运行的任务里丢弃，
    /// 只有这个 token 能说明它们没有处理。在各字段丢弃之前运行。
    fn drop(&mut self) {
        self.left.cancel();
    }
}

/// 有人说了而机器人不回答的话，直到会话记下它。
struct Heard {
    message: CustomMessage,
    /// 它占用的预算份额与回执，记下后一并释放。
    hold: (Option<InputPermit>, Receipt),
}

impl Worker {
    /// 下一条输入；等它期间处理当前阶段等到的事。路由结束了这个对话，或服务器停机时为 `None`。
    async fn next(&mut self) -> Option<WorkerInput> {
        loop {
            tokio::select! {
                // 停机先于还没收下的输入：它们留在 backlog 里等下次启动。输入先于工作的进展：
                // 审批卡片要等已到的输入都收下才发，收件箱有上限，所以只晚一会儿。
                biased;
                () = self.out.shared.stop.cancelled() => return None,
                input = self.inbox.recv() => return input,
                step = step(&mut self.phase, self.out.shared.config.idle) => match step {
                    Step::Slot(slot, open) => self.open_and_start(open, slot).await,
                    Step::Update(running, update) => running.update(&self.out, update).await,
                    Step::Redraw(running) => self.out.redraw_status(&running.ongoing, &mut running.steps).await,
                    Step::Ended(ended) => {
                        let Phase::Running(running) = self.phase.take() else {
                            unreachable!("the work that ended is still in the phase");
                        };
                        self.ended(ended, *running).await;
                    }
                    Step::Idle => return self.retire().await,
                },
            }
        }
    }

    /// 等进行中的运行结束，并发出它的结束方式；等待名额的输入不再运行。
    async fn wind_up(&mut self) {
        let mut running = match self.phase.take() {
            Phase::Running(running) => running,
            phase @ (Phase::Idle { .. } | Phase::Waiting { .. }) => {
                self.phase = phase;
                return;
            }
        };
        loop {
            match running.next().await {
                Progress::Update(update) => running.update(&self.out, update).await,
                // 马上就要说明它停下了。
                Progress::Redraw => running.steps.skip_redraw(),
                Progress::Ended(ended) => return self.ended(ended, *running).await,
            }
        }
    }

    /// 有空闲的运行名额时，运行等着的提问；没有提问时只记下听到的内容。
    /// 打开会话要设置它运行所需的东西，这只有拿到名额才允许。停机后不再开始，提问等下次启动。
    async fn begin(&mut self, open: Option<Opened>) {
        if self.out.shared.stop.is_cancelled() {
            self.phase = Phase::idle(open);
            return;
        }
        let slots = Arc::clone(&self.out.shared.run_slots);
        if let Ok(slot) = Arc::clone(&slots).try_acquire_owned() {
            return self.open_and_start(open, slot).await;
        }
        self.phase = Phase::Waiting {
            slot: Box::pin(slots.acquire_owned()),
            open,
        };
        if self.watched() > 0 {
            self.out.post(&self.out.replies().queued).await;
        }
    }

    /// 除非 `open` 已持有会话，否则打开会话，把听到的内容写进去，再在其中运行等着的提问；
    /// 没有提问，或当天用量已用完时，名额只用于记录，随即释放。
    async fn open_and_start(&mut self, open: Option<Opened>, slot: OwnedSemaphorePermit) {
        // 新建的会话从这次 @ 之前说过的内容开始，提问接着被丢弃时也一样。
        let mention = self.asked.first().and_then(|asked| asked.message.clone());
        // 当天用量用完后，提问被丢弃，与 `/cancel` 之后一样；听到的内容仍会写入。
        let over = if self.is_awaited() {
            self.out.daily_limit_refuses().await
        } else {
            !self.asked.is_empty() && self.out.daily_limit_reached()
        };
        if over {
            self.asked.clear();
            if self.heard.is_empty() {
                self.phase = Phase::idle(open);
                return;
            }
        }
        let open = match self.opened(open, mention.as_ref()).await {
            Ok(open) => open,
            Err(OpenFailure::Stopped) => return,
            // 没有人在等，所以只告诉运维人员。
            Err(OpenFailure::Failed(error)) if !self.is_awaited() => {
                self.out.failed(format!(
                    "cannot open the session; {} message(s) not recorded: {error}",
                    self.asked.len() + self.heard.len()
                ));
                self.asked.clear();
                self.heard.clear();
                return;
            }
            Err(OpenFailure::Failed(error)) => {
                self.asked.clear();
                return self.out.cannot_open(&error).await;
            }
        };
        let Some(Turn { prompt, asker }) = Turn::next(&self.out, &open.session, &mut self.asked).await else {
            self.phase = Phase::idle(Some(open));
            return;
        };
        self.out.bring_notes(&open.session).await;
        self.start(open, slot, Work::Run(prompt), asker).await;
    }

    /// 写入了听到的内容的对话会话；若 `open` 仍持有它则不重新打开。`mention` 是在等回答的 @，
    /// 新建的会话从它之前说过的内容开始。打开要等多久，取决于它等的东西：
    /// 平台的调用（每次都有上限）与会话的设置。
    async fn opened(&mut self, open: Option<Opened>, mention: Option<&MessageRef>) -> Result<Opened, OpenFailure> {
        let open = match open.filter(Opened::still_open) {
            Some(open) => open,
            None => {
                let (open, earlier) = tokio::select! {
                    () = self.out.shared.stop.cancelled() => return Err(OpenFailure::Stopped),
                    opened = self.out.open(mention) => opened.map_err(OpenFailure::Failed)?,
                };
                self.out.record_earlier(&open.session, earlier).await;
                // 写入期间停机：会话已经完整，提问等下次启动时在其中回答。
                if self.out.shared.stop.is_cancelled() {
                    return Err(OpenFailure::Stopped);
                }
                open
            }
        };
        self.record_in(&open.session).await;
        Ok(open)
    }

    /// 发出工作的状态卡片，把工作存进 backlog，然后为 `asker` 开始做 `work`。
    async fn start(&mut self, open: Opened, slot: OwnedSemaphorePermit, work: Work, asker: Asker) {
        let mut ongoing = Ongoing::new(self.out.key.clone(), &open.session, work.kind(), asker);
        if ongoing.asker.is_watching() {
            ongoing.status = self.out.post_status(&ongoing).await;
        }
        ongoing.keep(&self.out.shared).await;
        self.carry_out(open, slot, work, ongoing);
    }

    /// 在单独的任务里做 `work`，会话与运行名额由它占用直到结束；`ongoing` 是它在 backlog 中的记录。
    fn carry_out(&mut self, open: Opened, slot: OwnedSemaphorePermit, work: Work, ongoing: Ongoing) {
        let (sender, updates) = mpsc::channel(UPDATE_CAPACITY);
        let cancel = self.out.shared.stop.child_token();
        let work = work.run_in(open.session.clone(), sender, cancel.clone());
        self.phase = Phase::Running(Box::new(Running {
            task: tokio::spawn(work),
            updates,
            slot,
            ongoing,
            cards: Vec::new(),
            open,
            cancel,
            after: AfterRun::Continue,
            joined: None,
            steps: Steps::none(),
            started: Instant::now(),
        }));
    }

    /// 发出 `running` 所做工作的回答，停机打断的则留给下次启动；先把期间听到的内容写入，
    /// 再运行运行结束时的提问。工作先交出名额，让下一次运行像其他运行一样排队。`/new` 之后这些输入在新会话里运行；
    /// 服务器停机时它们留在 backlog 里。
    async fn ended(&mut self, ended: Result<Finished, String>, running: Running) {
        let Running {
            slot,
            mut ongoing,
            open,
            after,
            joined,
            steps,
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
        if after != AfterRun::Continue && (ongoing.asker.is_trigger() || !ongoing.asker.is_waiting()) {
            // 有人在场：要告诉他已经取消。
            ongoing.asker = Asker::Person;
        }
        // 人取消的到此为止，停机恰在其后到来时也一样。
        if cancelled && after == AfterRun::Continue && self.out.shared.stop.is_cancelled() {
            self.out.pause(ongoing, &steps, &open.session).await;
        } else {
            ongoing.settle_peer(&open.session);
            let ending = match ending_of(ended, self.out.replies()) {
                // 此前写的话已经在状态卡片上。
                Ending::Answer(_) | Ending::Notice(_) if ongoing.ends_quietly(&open.session) => Ending::Quiet,
                ending => ending,
            };
            self.out.deliver(ongoing, ending, &steps).await;
        }
        // `/cancel` 到达时已取走它丢弃的。
        let leftover = open.leftover();
        // 会话在对话不知情时被关闭（会话无法再写入记录时会自行关闭）：放掉它，重新打开后再回答。
        let open = if open.still_open() {
            Some(open)
        } else {
            self.let_go(open);
            None
        };
        let open = match after {
            AfterRun::Continue => open,
            AfterRun::Renew => self.out.start_over(open).await,
            AfterRun::Cancel { dropped } => {
                // 取消到达之前运行已经自行结束，所以它的回答不说明取消做了什么。
                if !cancelled {
                    self.out.answer_cancel(dropped).await;
                }
                open
            }
        };
        // 运行不接收的提问，在它留下的内容之后运行。
        let asker = joined.unwrap_or(Asker::Person);
        let leftover = leftover.into_iter().map(|input| Asked {
            input,
            message: None,
            asker: asker.clone(),
        });
        self.asked.splice(0..0, leftover);
        if self.asked.is_empty() {
            self.phase = Phase::idle(open);
            self.record_heard().await;
        } else {
            // 为运行打开会话时，先写入听到的内容。
            self.begin(open).await;
        }
    }

    /// 释放会话并告知路由，再等它的回答：它结束了这个对话（或在停机）时为 `None`；有消息正在路上时，
    /// 是那条消息，对话接着服务。
    async fn retire(&mut self) -> Option<WorkerInput> {
        if let Phase::Idle { open: Some(open), .. } = self.phase.take() {
            self.let_go(open);
        }
        let retire = Retire {
            key: self.out.key.clone(),
            received: self.received,
        };
        // 路由不再读取时服务器正在停机：收件箱随即关闭。
        self.retire_to.send(retire).await.ok();
        tokio::select! {
            biased;
            () = self.out.shared.stop.cancelled() => None,
            input = self.inbox.recv() => input,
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
