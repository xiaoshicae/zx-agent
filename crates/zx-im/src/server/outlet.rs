//! 对话往哪里发消息和报告，以及服务期间持有的会话。

use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zx_ai::{Image, Usage};
use zx_app::builtin::images::fit;
use zx_app::shutdown::next_event;
use zx_core::events::{RunOutcome, RunReport};
use zx_core::input::{Input, PendingInput};
use zx_core::session::SessionError;
use zx_core::transcript::{CustomMessage, TranscriptQuery};
use zx_core::{Agent, Session, SessionOptions, compaction};

use super::progress::{RunEvents, RunUpdate};
use super::render::Ending;
use super::shared::LatestSession;
use super::talk::{Asked, said, unusable};
use super::worktrees::Lease;
use super::{Replies, RunEnd, RunRecord, SessionKey, Shared, timed};
use crate::{Addressee, Attachment, Destination, ImChannel, ImageRef, MessageRef, Post, Replacement, Said, UserId};

/// 对话第一次回答之前读取的消息数，来自机器人第一次被 @ 的线程，或它被 @ 的聊天：足以跟上讨论，
/// 又少到不会挤占上下文。
const HISTORY_MESSAGES: usize = 50;
/// 太长、不适合以消息阅读的回答所发出的文件名。
const ANSWER_FILE: &str = "answer.md";
/// 模型能看到的单条消息中的图片最多几张：几张截图，同时携带它们的请求（每张图片最大 4.5 MiB）
/// 也远在模型 API 接受的范围内。
const MAX_IMAGES: usize = 4;
/// 从平台取回的图片文件的最大大小（在按模型 API 的上限调整之前）：比手机拍的照片还大。
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// 对话持有期间的会话。丢弃它会关闭会话，释放它在存储中的位置以及为它准备的一切。
pub(super) struct Opened {
    // 按 Session 的设计用法，与读取当前运行的任务共用：期间 worker 经它插话、
    // 取消运行和取走排队的输入。
    pub(super) session: Session,
    /// 让会话保持打开，直到经它关闭。
    agent: Agent,
    /// 会话在对话的 worktree 里工作时，留住那个 worktree。
    _worktree: Option<Lease>,
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.agent.close_session(self.session.id());
    }
}

impl Opened {
    /// 会话是否仍然打开：在对话持有期间被关闭后就不是了，会话在无法再写记录时会自行关闭。
    /// 问的是这个句柄，而不是 agent 的表，后者可能保存着在别处重新打开的同一个会话。
    pub(super) fn still_open(&self) -> bool {
        !self.session.is_closed()
    }

    /// 运行最后一次查看队列之后人们提的问题，它们会开始下一次运行。扩展排进队列的消息回到队列，
    /// 那次运行会在第一次请求前取走它。会话在对话持有期间被关闭时返回 [`SessionError::Closed`]。
    pub(super) fn leftover(&self) -> Result<Vec<Asked>, SessionError> {
        // 循环在每个步骤结束时查看输入，所以在最后一次查看之后发进的插话留在队列里。
        let queued = self.session.take_queued()?;
        let mut asked = Vec::new();
        for message in queued {
            match message.input() {
                Input::User { .. } => asked.push(Asked(message)),
                Input::Custom(_) => self.session.queues().steer(message),
            }
        }
        Ok(asked)
    }

    /// 运行最后一次查看队列之后人们提的问题，取自期间已关闭的会话：它不再接收输入，
    /// 它的队列比它存续得久。扩展为该会话排进队列的消息随它一起丢弃。
    pub(super) fn taken_back(&self) -> Vec<Asked> {
        let queues = self.session.queues();
        let queued = queues.take_all();
        queued
            .into_iter()
            .filter_map(|message| match message.input() {
                Input::User { .. } => Some(Asked(message)),
                Input::Custom(_) => None,
            })
            .collect()
    }
}

/// 运行中的对话的任务如何结束：提示词的运行，或 `/compact` 的。
pub(super) enum Finished {
    Run(RunReport),
    Compaction(compaction::Report),
}

impl Finished {
    /// 是否因为被取消而结束：被 `/cancel`、`/new` 或停机取消。
    pub(super) fn cancelled(&self) -> bool {
        match self {
            Self::Run(report) => report.outcome == RunOutcome::Cancelled,
            Self::Compaction(report) => report.outcome == compaction::Outcome::Cancelled,
        }
    }

    /// 它的各次回应的用量，包括失败的尝试与摘要的回应。
    pub(super) fn usage(&self) -> &Usage {
        match self {
            Self::Run(report) => &report.usage,
            Self::Compaction(report) => &report.usage,
        }
    }

    /// 运维人员的指标对它统计的内容：对话 `key` 的一次运行，用时 `duration_ms`。
    pub(super) fn record(&self, key: &SessionKey, duration_ms: u64) -> RunRecord {
        let (end, model_requests) = match self {
            Self::Run(report) => (RunEnd::Prompt(report.outcome), report.model_requests),
            Self::Compaction(report) => (RunEnd::Compaction(report.outcome), report.requests),
        };
        RunRecord {
            key: key.clone(),
            end,
            model_requests,
            usage: self.usage().clone(),
            duration_ms,
        }
    }
}

/// 说明对话的工作还在进行的消息（[`Replies::working`]），工作结束时的内容会取代它。
pub(super) enum Status {
    /// 发送它失败了：工作结束时的内容单独发出。
    Missing,
    /// 它之后没有发过别的：工作结束时的内容替换它。
    Latest(MessageRef),
    /// 它之后发了一张审批卡片：回答发在卡片下面，这样最后读到，
    /// 状态说明这一点（[`Replies::answer_below`]）；通知则替换它。
    Covered(MessageRef),
}

impl Status {
    /// 状态之后发了一张审批卡片。
    pub(super) fn cover(&mut self) {
        *self = match std::mem::replace(self, Self::Missing) {
            Self::Latest(posted) | Self::Covered(posted) => Self::Covered(posted),
            Self::Missing => Self::Missing,
        };
    }
}

/// 对话往哪里发消息和报告。与 worker（`worker.rs`）分开，这样发送只借用这些字段，worker
/// 自己的状态仍归 worker。
pub(super) struct Outlet {
    pub(super) key: SessionKey,
    pub(super) to: Destination,
    pub(super) channel: Arc<dyn ImChannel>,
    pub(super) shared: Arc<Shared>,
}

impl Outlet {
    /// 在对话中发文本。失败会报告给运维人员，并返回 `None`。
    pub(super) async fn post(&self, text: String) -> Option<MessageRef> {
        self.send(&Post::Text(text)).await
    }

    /// 在对话中发 `message`。失败会报告给运维人员，并返回 `None`。
    async fn send(&self, message: &Post) -> Option<MessageRef> {
        self.shared
            .bounded(Some(&self.key), "post", self.channel.send(&self.to, message))
            .await
    }

    /// 当天的用量（所有聊天的或本对话所在聊天的）是否已没有余量在这里开始新工作；
    /// 是的话告诉对话（[`Replies::daily_limit`]）。
    pub(super) async fn daily_limit_refuses(&self) -> bool {
        let reached = self.shared.daily_limit_reached(&self.key.platform, &self.key.chat);
        if reached {
            self.post(self.replies().daily_limit.clone()).await;
        }
        reached
    }

    /// 把本对话的工作所用的 `usage` 计入当天。
    pub(super) async fn spend(&self, usage: &Usage) {
        self.shared.spend(&self.key, usage).await;
    }

    /// 发出工作还在进行的消息（[`Replies::working`]），并在工作继续之前保存下来：此后进程若结束，
    /// 下次启动会替换它。
    pub(super) async fn post_status(&self) -> Status {
        match self.post(self.replies().working.clone()).await {
            Some(status) => {
                self.shared.keep_status(&self.key, &status).await;
                Status::Latest(status)
            }
            None => Status::Missing,
        }
    }

    /// 替换一条已发的消息；没有替换时为 false。失败会报告给运维人员。
    pub(super) async fn replace(&self, posted: &MessageRef, replacement: &Replacement) -> bool {
        let act = format!("update message {}", posted.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.update(posted, replacement))
            .await
            .is_some()
    }

    /// 打开对话的会话，或创建它的第一个会话。只有为 `mention`
    /// 创建的第一个会话会记录在它之前说过的内容（[`Self::said_before`]），
    /// 这些内容在创建会话之前读取：会话要么带着之前的内容开始，要么不创建。对话已有的会话（例如
    /// `/new` 开始的）原样打开，不管里面内容多少。
    ///
    /// 存储里已经没有的会话（例如文件被删除的），报告后当作新对话替换；其他失败由调用方报告，
    /// 下一条消息会再试。
    pub(super) async fn open(&self, mention: Option<&MessageRef>) -> Result<Opened, String> {
        let shared = &self.shared;
        if let Some(LatestSession { id, cwd }) = shared.session_of(&self.key) {
            let worktree = match &shared.worktrees {
                Some(worktrees) if worktrees.holds(&self.key, &cwd) => Some(worktrees.lease(&self.key).await?),
                // 用 worktree 之前开始的会话，仍在原来的目录里。
                _ => None,
            };
            match shared.agent_of(&self.key).open_session(&id).await {
                Ok(session) => return Ok(self.hold(session, worktree)),
                Err(error) if !self.still_kept(&id).await => {
                    self.failed(format!("session {id} is gone ({error:#}); a new one is made"));
                }
                Err(error) => return Err(format!("{error:#}")),
            }
        }
        let earlier = match mention {
            Some(mention) => self.said_before(mention).await,
            None => Vec::new(),
        };
        let opened = self.create().await?;
        for content in earlier {
            if let Err(error) = opened.session.append_custom_message(said(content, None)).await {
                self.failed(format!("cannot record the thread: {error}"));
                break;
            }
        }
        Ok(opened)
    }

    /// 存储里是否还有对话的会话 `id`。无法判断的存储算作有，这样一时的失败永远不会开始新会话。
    async fn still_kept(&self, id: &str) -> bool {
        let query = TranscriptQuery {
            labels: self.key.labels(),
            ..TranscriptQuery::default()
        };
        match self.shared.agent_of(&self.key).session_headers(&query).await {
            Ok(headers) => headers.iter().any(|header| header.id == id),
            Err(_) => true,
        }
    }

    /// 创建一个带对话标签的会话，从此它就是对话最新的会话；之前的会话保留。
    pub(super) async fn create(&self) -> Result<Opened, String> {
        let worktree = match &self.shared.worktrees {
            Some(worktrees) => Some(worktrees.lease(&self.key).await?),
            None => None,
        };
        let cwd = worktree.as_ref().map_or(&self.shared.cwd, |worktree| &worktree.cwd);
        let options = SessionOptions {
            labels: self.key.labels(),
            ..SessionOptions::new(cwd)
        };
        let created = self.shared.agent_of(&self.key).create_session(options).await;
        // 完整的原因链。
        let session = created.map_err(|error| format!("{error:#}"))?;
        self.shared.go_on_in(&self.key, session.id(), session.cwd());
        Ok(self.hold(session, worktree))
    }

    /// 对话所持有的 `session`；它在对话的 `worktree` 里工作时连同它。
    fn hold(&self, session: Session, worktree: Option<Lease>) -> Opened {
        Opened {
            session,
            agent: self.shared.agent_of(&self.key).clone(),
            _worktree: worktree,
        }
    }

    /// 取代 `open`（此前持有的会话）的新会话，并在对话中说明：这是对话从此持有的会话。它立即创建，
    /// 所以不管下一条消息之前发生什么，它都是对话最新的会话：对话被释放或进程重启后，
    /// 都在它里面继续。无法创建会话时在对话中报告，对话仍留在 `open` 中；`stop`（服务端停止）
    /// 结束等待时也是如此。
    pub(super) async fn start_over(&self, open: Option<Opened>, stop: &CancellationToken) -> Option<Opened> {
        let created = tokio::select! {
            // 命令留在 backlog 中，等下次启动。
            () = stop.cancelled() => return open,
            created = self.create() => created,
        };
        match created {
            Ok(opened) => {
                // 此前持有的会话在这里关闭；它仍留在存储中。
                drop(open);
                self.post(self.replies().new_session.clone()).await;
                Some(opened)
            }
            Err(error) => {
                self.cannot_open(&error).await;
                open
            }
        }
    }

    /// 回答 `/cancel`，它丢弃了 `dropped` 条已提出的输入：
    /// 说明已取消它们（[`Replies::cancelled`]），
    /// 一条也没丢弃时说明没有可取消的（[`Replies::nothing_to_cancel`]）。
    pub(super) async fn answer_cancel(&self, dropped: usize) {
        let replies = self.replies();
        let text = if dropped == 0 {
            replies.nothing_to_cancel.clone()
        } else {
            replies.cancelled.clone()
        };
        self.post(text).await;
    }

    /// 告诉对话和运维人员，它的会话打不开。
    pub(super) async fn cannot_open(&self, error: &str) {
        self.post(format!("{}{error}", self.replies().cannot_open)).await;
        self.failed(format!("cannot open the session: {error}"));
    }

    /// 发出审批请求的卡片。错误说明为什么没人能做决定。
    pub(super) async fn post_card(&self, card: &Post) -> Result<MessageRef, String> {
        let post = self.channel.send(&self.to, card);
        timed("post the approval request", post).await
    }

    /// 在 `session` 中把 `prompt` 运行到结束，就像运行的任务那样。它的审批，以及它接着继续的回答，
    /// 经 `updates` 交给 worker；`stop`（服务端停止）取消这次运行，运行仍会被读到结束。
    pub(super) fn run(
        &self,
        session: &Session,
        prompt: PendingInput,
        updates: &mpsc::Sender<RunUpdate>,
        stop: CancellationToken,
    ) -> impl Future<Output = Result<Finished, SessionError>> + Send + 'static {
        let session = session.clone();
        let mut events = RunEvents::new(updates.clone(), self.key.clone(), Arc::clone(&self.shared.sink));
        async move {
            let mut run = session.send(prompt)?;
            while let Some(event) = next_event(&mut run, &session, &stop).await {
                events.forward(&event);
            }
            Ok(Finished::Run(run.wait().await))
        }
    }

    /// 摘要 `session` 的较早部分，直到摘要结束，就像 `/compact` 的任务那样；`stop`
    /// 像取消运行一样取消它。
    pub(super) fn compact(
        &self,
        session: &Session,
        stop: CancellationToken,
    ) -> impl Future<Output = Result<Finished, SessionError>> + Send + 'static {
        let session = session.clone();
        async move {
            let mut run = session.compact()?;
            while next_event(&mut run, &session, &stop).await.is_some() {}
            Ok(Finished::Compaction(run.wait().await))
        }
    }

    /// 把 `ending` 放到状态所在的位置；若是回答，且状态已被卡片盖住，或对话里可能有同伴，
    /// 则另发在下面：同伴听不到对消息的改动。没有发过状态时单独发出。
    ///
    /// 回答同伴 `asker` 的提问时 @ 它，不管多长都以文本发出，因为它打不开附件。
    pub(super) async fn end(&self, ending: Ending, status: Status, asker: Option<&UserId>) {
        let long = |answer: &str| answer.chars().count() > self.shared.long_answer_chars.get();
        let ending = match ending {
            Ending::Answer(answer) if asker.is_none() && long(&answer) => self.attach(answer).await,
            ending => ending,
        };
        let below = asker.is_some() || self.among_peers() || matches!(status, Status::Covered(_));
        match (ending, status) {
            (Ending::Answer(answer), Status::Latest(posted) | Status::Covered(posted)) if below => {
                self.answer_below(answer, posted, asker).await;
            }
            (Ending::Answer(text) | Ending::Notice(text), Status::Latest(posted) | Status::Covered(posted)) => {
                self.replace_status(text, posted).await;
            }
            (Ending::Answer(answer), Status::Missing) => {
                self.post_answer(&answer, asker).await;
            }
            (Ending::Notice(text), Status::Missing) => {
                self.post(text).await;
            }
        }
    }

    /// 对话里可能有同伴：它是一个线程，所在的平台上有同伴。
    fn among_peers(&self) -> bool {
        self.key.thread.is_some() && self.shared.has_peers(&self.key.platform)
    }

    /// `user` 是不是本对话所在平台上的同伴。
    pub(super) fn is_peer(&self, user: &str) -> bool {
        self.shared.is_peer(&self.key.platform, user)
    }

    /// 把太长、不适合以消息阅读的 `answer` 以 Markdown 文件发出：
    /// 工作结束时的内容就是一条说明此事的提示；文件发不出时则是回答本身，并报告给运维人员。
    async fn attach(&self, answer: String) -> Ending {
        let file = Attachment {
            name: ANSWER_FILE.into(),
            bytes: answer.into_bytes(),
        };
        let act = format!("post the answer as {ANSWER_FILE}");
        let sent = self.channel.send_file(&self.to, &file);
        match self.shared.bounded(Some(&self.key), &act, sent).await {
            Some(()) => Ending::Notice(self.replies().answer_attached.clone()),
            None => Ending::Answer(String::from_utf8(file.bytes).expect("the bytes of a String are UTF-8")),
        }
    }

    /// 用 `text` 替换状态 `posted`，状态无法替换时发出 `text`。
    async fn replace_status(&self, text: String, posted: MessageRef) {
        // 先忘掉：进程若在两步之间结束，状态仍说工作还在进行，就像保存状态之前那样；
        // 反过来的顺序可能让下次启动替换掉这段文字。
        self.shared.forget_status(&self.key, &posted).await;
        let replacement = Replacement::Text(text);
        // 状态已经忘掉，不另发的话它会一直说工作还在进行。
        // 平台已经收下却仍算失败的更新（超时的更新可能如此）会让文字出现两次：总比从不出现好。
        if !self.replace(&posted, &replacement).await
            && let Replacement::Text(text) = replacement
        {
            self.post(text).await;
        }
    }

    /// 把 `answer` 另发在状态 `posted` 与其后的内容下面，并让状态说明这一点。回答发不出时改为替换状态。
    async fn answer_below(&self, answer: String, posted: MessageRef, asker: Option<&UserId>) {
        // 先忘掉，同 `replace_status`。
        self.shared.forget_status(&self.key, &posted).await;
        let text = if self.post_answer(&answer, asker).await {
            self.replies().answer_below.clone()
        } else {
            // 没发出：回答占据状态的位置，在卡片上面，总比哪里都没有好。
            answer
        };
        self.replace(&posted, &Replacement::Text(text)).await;
    }

    /// 单独发出 `answer`，回答同伴 `asker` 的提问时 @ 它；没有发出时为 false。失败会报告给运维人员。
    async fn post_answer(&self, answer: &str, asker: Option<&UserId>) -> bool {
        let Some(asker) = asker else {
            return self.post(answer.to_string()).await.is_some();
        };
        let act = format!("mention {asker}");
        let mention = self.channel.mention(&self.to, asker, answer);
        self.shared.bounded(Some(&self.key), &act, mention).await.is_some()
    }

    pub(super) fn failed(&self, error: String) {
        self.shared.failed(Some(&self.key), error);
    }

    /// 把听到的 `message` 写进 `session`；写不进时告诉运维人员。
    pub(super) async fn record(&self, session: &Session, message: CustomMessage) {
        if let Err(error) = session.append_custom_message(message).await {
            self.failed(format!("cannot record a message: {error}"));
        }
    }

    /// 模型读到的 `text`：在群里前面加上发送人的名字，因为那里有好几个人说话。
    pub(super) async fn attributed(&self, sender: &UserId, text: &str) -> String {
        if self.key.thread.is_none() {
            return text.to_string();
        }
        let name = self.shared.name_of(self.channel.as_ref(), &self.key, sender).await;
        format!("{name}: {text}")
    }

    /// `message` 中模型能看到的图片，从平台取回并按模型 API 的上限调整；看不到的每张写一行原因：
    /// 超出 [`MAX_IMAGES`] 的、不是 API 接受的图片的，
    /// 以及没能在出站超时内取回的（后者也报告给运维人员）。
    pub(super) async fn images(&self, message: &MessageRef, attached: &[ImageRef]) -> (Vec<Image>, Vec<String>) {
        let mut images = Vec::new();
        let mut notes = Vec::new();
        for (index, image) in attached.iter().enumerate() {
            if index >= MAX_IMAGES {
                let reason = format!("the bot takes at most {MAX_IMAGES} images of a message");
                notes.push(unusable(image, &reason));
                continue;
            }
            let fetch = self.channel.image(message, image, MAX_IMAGE_BYTES);
            let bytes = match timed("fetch it", fetch).await {
                Ok(bytes) => bytes,
                Err(reason) => {
                    self.failed(format!("image {} of message {}: {reason}", image.name, message.id));
                    notes.push(unusable(image, &reason));
                    continue;
                }
            };
            match fit(bytes).await {
                Ok(fitted) => images.push(fitted.image),
                Err(reason) => notes.push(unusable(image, &reason)),
            }
        }
        (images, notes)
    }

    /// 向发送人表示消息已送到正在回答的运行。失败会报告给运维人员。
    pub(super) async fn acknowledge(&self, message: &MessageRef) {
        let act = format!("acknowledge message {}", message.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.acknowledge(message))
            .await;
    }

    /// `mention`（开始对话第一个会话的那次 @ 机器人）之前说过的内容，按模型读取的形式：
    /// 这样第一次回答就知道它加入的是什么讨论。在别人开的线程里，读这个线程；对直接发在聊天里、
    /// 会开出线程的 @，读机器人上次在那里被 @ 之后聊天里说的内容，依据平台保存的消息，
    /// 而不是服务端自己的标记。私聊里没有，平台给不出时也没有，后者会报告。
    ///
    /// 线程读到现在为止，会话等运行名额时这可能比 `mention` 晚很多；其后的内容被截掉，
    /// 因为它们会作为单独的消息进入会话。读到的消息里没有 `mention` 时，全部保留。
    async fn said_before(&self, mention: &MessageRef) -> Vec<String> {
        let Some(thread) = &self.key.thread else {
            return Vec::new();
        };
        let history = if thread.0 == mention.id.0 {
            let read = self.channel.chat_history(mention, HISTORY_MESSAGES);
            let history = self.shared.bounded(Some(&self.key), "read the chat", read).await;
            history.map(|history| since_last_mention(before(history, mention)))
        } else {
            let read = self.channel.thread_history(&self.to, HISTORY_MESSAGES);
            let history = self.shared.bounded(Some(&self.key), "read the thread", read).await;
            history.map(|history| before(history, mention))
        };
        // 失败已报告；对话在没有之前消息的情况下继续。
        let Some(history) = history else {
            return Vec::new();
        };
        let mut earlier = Vec::new();
        for message in history {
            earlier.push(self.attributed(&message.sender, &message.text).await);
        }
        earlier
    }

    pub(super) fn replies(&self) -> &Replies {
        &self.shared.replies
    }
}

/// `history` 中 `mention` 之前的消息；`mention` 不在其中时为全部。
fn before(mut history: Vec<Said>, mention: &MessageRef) -> Vec<Said> {
    if let Some(position) = history.iter().position(|said| said.id == mention.id) {
        history.truncate(position);
    }
    history
}

/// `history` 中最近一条发给机器人的消息之后的消息：机器人上次被 @ 之后说的内容，那次 @
/// 的对话还没有读过。没有发给机器人的消息时为全部。
fn since_last_mention(mut history: Vec<Said>) -> Vec<Said> {
    if let Some(last) = history.iter().rposition(|said| said.addressee == Addressee::Bot) {
        history.drain(..=last);
    }
    history
}
