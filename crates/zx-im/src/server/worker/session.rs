//! 对话服务期间持有的会话（[`Opened`]）：打开、新建或换成新的，往里记下听到的内容，以及在其中做的工作（[`Work`]）。

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zx_app::shutdown::next_event;
use zx_core::input::{Input, PendingInput};
use zx_core::session::SessionError;
use zx_core::transcript::{CustomMessage, TranscriptQuery};
use zx_core::{Agent, Session, SessionOptions};

use super::outlet::Outlet;
use super::progress::{RunUpdate, update};
use super::render::Finished;
use crate::MessageRef;
use crate::server::ongoing::Kind;
use crate::server::shared::LatestSession;
use crate::server::talk::said;
use crate::server::worktrees::Lease;

/// 对话持有期间的会话。丢弃它会关闭会话，释放它在存储中的位置以及为它准备的一切。
pub(super) struct Opened {
    // 按 Session 的设计用法，与读取当前运行的任务共用：期间 worker 经它插话和取走排队的输入。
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

    /// 运行结束后队列里剩下的、人们提的问题，它们会开始下一次运行：循环在每个步骤结束时查看输入，
    /// 所以在最后一次查看之后发进的插话留在队列里。会话已关闭时也一样，它的队列比它存续得久。
    /// 扩展排进队列的消息回到队列，那次运行会在第一次请求前取走它；会话已关闭时，
    /// 那次运行在重新打开的会话里，这些消息随旧的队列丢弃。
    pub(super) fn leftover(&self) -> Vec<PendingInput> {
        let queues = self.session.queues();
        let mut left = Vec::new();
        for input in queues.take_all() {
            match input.input() {
                Input::User { .. } => left.push(input),
                Input::Custom(_) => {
                    queues.steer(input);
                }
            }
        }
        left
    }
}

impl Outlet {
    /// 打开对话的会话，或创建它的第一个会话。只有为 `mention` 创建的第一个会话会记录在它之前说过的内容
    /// （[`Self::said_before`]），这些内容在创建会话之前读取，随会话一起返回，由调用方写入
    /// （[`Self::record_earlier`]）：停机可以打断这个 future，却不能让写入停在中途。
    /// 对话已有的会话（例如 `/new` 开始的）原样打开，不管里面内容多少，没有要写入的。
    ///
    /// 存储里已经没有的会话（例如文件被删除的），报告后当作新对话替换；其他失败由调用方报告，
    /// 下一条消息会再试。
    pub(super) async fn open(&self, mention: Option<&MessageRef>) -> Result<(Opened, Vec<String>), String> {
        let shared = &self.shared;
        if let Some(LatestSession { id, cwd }) = shared.session_of(&self.key) {
            let worktree = match &shared.config.worktrees {
                Some(worktrees) if worktrees.holds(&self.key, &cwd) => Some(worktrees.lease(&self.key).await?),
                // 用 worktree 之前开始的会话，仍在原来的目录里。
                _ => None,
            };
            match shared.agent_of(&self.key).open_session(&id).await {
                Ok(session) => return Ok((self.hold(session, worktree), Vec::new())),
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
        Ok((self.create().await?, earlier))
    }

    /// 把对话开始之前说过的 `earlier` 写进它刚创建的 `session`。写到一半停下的会话以后不会补上其余的，
    /// 所以调用方要等它写完。写不进时告诉运维人员。
    pub(super) async fn record_earlier(&self, session: &Session, earlier: Vec<String>) {
        for content in earlier {
            if let Err(error) = session.append_custom_message(said(content, None)).await {
                return self.failed(format!("cannot record the thread: {error}"));
            }
        }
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
        let worktree = match &self.shared.config.worktrees {
            Some(worktrees) => Some(worktrees.lease(&self.key).await?),
            None => None,
        };
        let cwd = worktree
            .as_ref()
            .map_or(&self.shared.config.cwd, |worktree| &worktree.cwd);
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
    /// 所以不管下一条消息之前发生什么，它都是对话最新的会话：对话被释放或进程重启后，都在它里面继续。
    /// 无法创建会话时在对话中报告，对话仍留在 `open` 中；服务端停止结束等待时也是如此。
    pub(super) async fn start_over(&self, open: Option<Opened>) -> Option<Opened> {
        let created = tokio::select! {
            // 空闲或等待中收到的 `/new` 留在 backlog 里等下次启动；先停下运行的那个已经处理过，
            // 不再生效。
            () = self.shared.stop.cancelled() => return open,
            created = self.create() => created,
        };
        match created {
            Ok(opened) => {
                // 此前持有的会话在这里关闭；它仍留在存储中。
                drop(open);
                self.post(&self.replies().new_session).await;
                Some(opened)
            }
            Err(error) => {
                self.cannot_open(&error).await;
                open
            }
        }
    }

    /// 聊天的笔记在 `session` 里不是现在的样子时，写进去。
    pub(super) async fn bring_notes(&self, session: &Session) {
        if let Some(notes) = &self.shared.config.notes
            && let Some(news) = notes.news(&self.key.chat(), session).await
        {
            self.record(session, news).await;
        }
    }

    /// 把 `message` 写进 `session`；写不进时告诉运维人员。
    pub(super) async fn record(&self, session: &Session, message: CustomMessage) {
        if let Err(error) = session.append_custom_message(message).await {
            self.failed(format!("cannot record a message: {error}"));
        }
    }
}

/// 对话在会话里做的一项工作。
pub(super) enum Work {
    /// 运行这个提示词。
    Run(PendingInput),
    /// 接着做会话里没做完的运行。
    Continue,
    /// `/compact`：摘要会话较早的部分。
    Compact,
}

impl Work {
    /// 它是什么，按 backlog 中的记录所写。
    pub(super) fn kind(&self) -> Kind {
        match self {
            Self::Run(_) | Self::Continue => Kind::Run,
            Self::Compact => Kind::Compaction,
        }
    }

    /// 在 `session` 中把工作做到结束。运行的审批，以及它接着继续的回答，经 `updates` 交给 worker；
    /// `cancel`（对话的命令或服务端停止）取消它，它仍会被读到结束。
    pub(super) async fn run_in(
        self,
        session: Session,
        updates: mpsc::Sender<RunUpdate>,
        cancel: CancellationToken,
    ) -> Result<Finished, SessionError> {
        let mut run = match self {
            Self::Run(prompt) => session.send(prompt)?,
            Self::Continue => session.continue_run()?,
            Self::Compact => {
                let mut run = session.compact()?;
                while next_event(&mut run, &session, &cancel).await.is_some() {}
                return Ok(Finished::Compaction(run.wait().await));
            }
        };
        let mut answer = None;
        while let Some(event) = next_event(&mut run, &session, &cancel).await {
            if let Some(update) = update(event, &mut answer) {
                // worker 从不等运行而不读更新，所以这里不会互相等待；worker 已结束时没人需要它。
                updates.send(update).await.ok();
            }
        }
        Ok(Finished::Run(run.wait().await))
    }
}
