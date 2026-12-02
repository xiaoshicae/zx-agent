//! Where a conversation posts and reports, the session it holds while it serves, and how the
//! model reads what people said there.

use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zx_agent::ai::{Image, Usage};
use zx_agent::builtin::images::fit;
use zx_agent::events::{RunOutcome, RunReport};
use zx_agent::input::{Input, PendingInput};
use zx_agent::session::SessionError;
use zx_agent::transcript::{CustomMessage, CustomType, SessionQuery};
use zx_agent::{Agent, Session, SessionOptions, compaction};
use zx_app::shutdown::next_event;

use super::progress::{RunEvents, RunUpdate};
use super::render::Ending;
use super::{Replies, RunEnd, RunRecord, SessionKey, Shared, timed};
use crate::{Addressee, Attachment, Destination, ImChannel, ImageRef, MessageRef, Post, Replacement, Said, UserId};

/// Messages read before the first answer of a conversation, from a thread the bot is first
/// mentioned in or from a chat it is mentioned in: enough to follow a discussion, few enough
/// not to crowd the context.
const HISTORY_MESSAGES: usize = 50;
/// The kind of the custom messages that record what people said without the bot answering.
const SAID_TYPE: &str = "im_message";
/// The file an answer too long to read as messages is posted as.
const ANSWER_FILE: &str = "answer.md";
/// The most images of one message the model sees: a few screenshots, while the requests
/// that carry them, each image up to 4.5 MiB, stay well within what the model APIs take.
const MAX_IMAGES: usize = 4;
/// The largest image file fetched from a platform, before it is fitted to the model APIs'
/// limits: more than a phone's photograph takes.
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// The session while the conversation holds it. Dropping it closes the session, which frees
/// its place in the storage and everything set up for it.
pub(super) struct Opened {
    // Shared with the task that reads the current run, as a Session is meant to be:
    // meanwhile the worker steers, cancels and takes queued input through it.
    pub(super) session: Session,
    /// Keeps the session open until it is closed there.
    agent: Agent,
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.agent.close_session(self.session.id());
    }
}

impl Opened {
    /// Whether the session is still open: not once it was closed while the conversation held
    /// it, as a session closes itself when it can no longer write its records. Asks this
    /// handle, not the agent's table, which may hold the session opened again elsewhere.
    pub(super) fn still_open(&self) -> bool {
        !self.session.is_closed()
    }

    /// What people asked after the run's last look at the queue, which starts the next run.
    /// A message an extension queued goes back to the queue, which that run takes before its
    /// first request. [`SessionError::Closed`] for a session that was closed while the
    /// conversation held it.
    pub(super) fn leftover(&self) -> Result<Vec<Asked>, SessionError> {
        // The loop looks for input at the end of each step, so a message steered after the
        // last look waits in the queue.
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

    /// What people asked after the run's last look at the queue, from a session that closed
    /// meanwhile: it takes no more input, and its queues outlive it. A message an extension
    /// queued for that session goes with it.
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

/// What a person asked the bot: the text as the model reads it, and who sent it.
pub(super) struct Asked(pub(super) PendingInput);

impl Asked {
    /// Several messages as one prompt, with the images of all, which holds what each held
    /// until the session records it; the sender of the last message is whom the answer is
    /// for.
    pub(super) fn joined(asked: Vec<Self>) -> PendingInput {
        let mut texts = Vec::with_capacity(asked.len());
        let mut images = Vec::new();
        let mut actor = None;
        let mut holds = Vec::with_capacity(asked.len());
        for Asked(pending) in asked {
            let (input, hold) = pending.into_parts();
            if let Input::User {
                text,
                images: sent,
                actor: sender,
            } = input
            {
                texts.push(text);
                images.extend(sent);
                actor = sender;
            }
            holds.extend(hold);
        }
        let prompt = Input::User {
            text: texts.join("\n\n"),
            images,
            actor,
        };
        PendingInput::held(prompt, holds)
    }
}

/// How the task of a running conversation ended: a prompt's run, or `/compact`'s.
pub(super) enum Finished {
    Run(RunReport),
    Compaction(compaction::Report),
}

impl Finished {
    /// Whether it ended because it was cancelled: by `/cancel`, by `/new` or by the stop.
    pub(super) fn cancelled(&self) -> bool {
        match self {
            Self::Run(report) => report.outcome == RunOutcome::Cancelled,
            Self::Compaction(report) => report.outcome == compaction::Outcome::Cancelled,
        }
    }

    /// What its responses used, those of failed attempts and summaries included.
    pub(super) fn usage(&self) -> &Usage {
        match self {
            Self::Run(report) => &report.usage,
            Self::Compaction(report) => &report.usage,
        }
    }

    /// What the operator's metrics count of it, a run of the conversation `key` that took
    /// `duration_ms`.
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

/// The message that says that the conversation's work goes on ([`Replies::working`]), which
/// what ends the work takes the place of.
pub(super) enum Status {
    /// Posting it failed: what ends the work is posted on its own.
    Missing,
    /// Nothing was posted after it: what ends the work replaces it.
    Latest(MessageRef),
    /// An approval card was posted after it: an answer goes below the card, where it is read
    /// last, and the status says so ([`Replies::answer_below`]); a notice replaces it.
    Covered(MessageRef),
}

impl Status {
    /// An approval card was posted after the status.
    pub(super) fn cover(&mut self) {
        *self = match std::mem::replace(self, Self::Missing) {
            Self::Latest(posted) | Self::Covered(posted) => Self::Covered(posted),
            Self::Missing => Self::Missing,
        };
    }
}

/// Where the conversation posts and reports. Separate from the worker (`worker.rs`) so that
/// posting borrows only these fields while the worker's own state stays with the worker.
pub(super) struct Outlet {
    pub(super) key: SessionKey,
    pub(super) to: Destination,
    pub(super) channel: Arc<dyn ImChannel>,
    pub(super) shared: Arc<Shared>,
}

impl Outlet {
    /// Post text in the conversation. A failure is reported to the operator and returns `None`.
    pub(super) async fn post(&self, text: String) -> Option<MessageRef> {
        self.send(&Post::Text(text)).await
    }

    /// Post `message` in the conversation. A failure is reported to the operator and returns
    /// `None`.
    async fn send(&self, message: &Post) -> Option<MessageRef> {
        self.shared
            .bounded(Some(&self.key), "post", self.channel.send(&self.to, message))
            .await
    }

    /// Whether the day's usage, of all chats or of this conversation's, leaves no room for
    /// new work here; the conversation is then told so ([`Replies::daily_limit`]).
    pub(super) async fn daily_limit_refuses(&self) -> bool {
        let reached = self.shared.daily_limit_reached(&self.key.platform, &self.key.chat);
        if reached {
            self.post(self.replies().daily_limit.clone()).await;
        }
        reached
    }

    /// Count `usage`, what work of this conversation used, as the day's.
    pub(super) async fn spend(&self, usage: &Usage) {
        self.shared.spend(&self.key, usage).await;
    }

    /// Post that the work goes on ([`Replies::working`]), kept before the work goes on:
    /// should the process end from here on, the next start replaces it.
    pub(super) async fn post_status(&self) -> Status {
        match self.post(self.replies().working.clone()).await {
            Some(status) => {
                self.shared.keep_status(&self.key, &status).await;
                Status::Latest(status)
            }
            None => Status::Missing,
        }
    }

    /// Replace a posted message; false when it was not replaced. A failure is reported to the
    /// operator.
    pub(super) async fn replace(&self, posted: &MessageRef, replacement: &Replacement) -> bool {
        let act = format!("update message {}", posted.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.update(posted, replacement))
            .await
            .is_some()
    }

    /// Open the conversation's session, or create its first one. Only that first session,
    /// created for `mention`, records what was said before it ([`Self::said_before`]), which
    /// is read before the session is made: a session either starts with what came before or
    /// is not made. A session the conversation has already, such as one `/new` started, is
    /// opened as it is, however little it holds.
    ///
    /// A session the storage no longer has, such as one whose file was removed, is reported
    /// and replaced as if the conversation were new; any other failure is the caller's to
    /// report, and the next message tries again.
    pub(super) async fn open(&self, mention: Option<&MessageRef>) -> Result<Opened, String> {
        let shared = &self.shared;
        if let Some(id) = shared.session_of(&self.key) {
            match shared.agent_of(&self.key).open_session(&id).await {
                Ok(session) => return Ok(self.hold(session)),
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
            if let Err(error) = opened.session.append_custom_message(said(content)).await {
                self.failed(format!("cannot record the thread: {error}"));
                break;
            }
        }
        Ok(opened)
    }

    /// Whether the storage still has the conversation's session `id`. A storage that cannot
    /// tell counts as having it, so that a passing failure never starts a new session.
    async fn still_kept(&self, id: &str) -> bool {
        let query = SessionQuery {
            labels: self.key.labels(),
            ..SessionQuery::default()
        };
        match self.shared.agent_of(&self.key).session_headers(&query).await {
            Ok(headers) => headers.iter().any(|header| header.id == id),
            Err(_) => true,
        }
    }

    /// Create a session with the conversation's labels, which is its latest one from now
    /// on; the earlier ones are kept.
    pub(super) async fn create(&self) -> Result<Opened, String> {
        let options = SessionOptions {
            labels: self.key.labels(),
            ..SessionOptions::new(&self.shared.cwd)
        };
        let created = self.shared.agent_of(&self.key).create_session(options).await;
        // The whole chain of causes.
        let session = created.map_err(|error| format!("{error:#}"))?;
        self.shared.go_on_in(&self.key, session.id());
        Ok(self.hold(session))
    }

    /// `session`, as the conversation holds it.
    fn hold(&self, session: Session) -> Opened {
        Opened {
            session,
            agent: self.shared.agent_of(&self.key).clone(),
        }
    }

    /// A new session in place of `open`, the one held so far, said in the conversation: the
    /// session the conversation holds from now on. Created at once, it is the conversation's
    /// latest session whatever happens before the next message: a conversation that is
    /// released, or a process that restarts, goes on in it. A session that cannot be created
    /// is reported in the conversation, which then stays in `open`, as it does when `stop`,
    /// the server stopping, ends the wait.
    pub(super) async fn start_over(&self, open: Option<Opened>, stop: &CancellationToken) -> Option<Opened> {
        let created = tokio::select! {
            // The command stays in the backlog, for the next start.
            () = stop.cancelled() => return open,
            created = self.create() => created,
        };
        match created {
            Ok(opened) => {
                // The session held so far is closed here; it stays in the storage.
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

    /// Answer `/cancel`, which dropped `dropped` inputs that were asked: that it cancelled them
    /// ([`Replies::cancelled`]), or, with none dropped, that there was nothing to cancel
    /// ([`Replies::nothing_to_cancel`]).
    pub(super) async fn answer_cancel(&self, dropped: usize) {
        let replies = self.replies();
        let text = if dropped == 0 {
            replies.nothing_to_cancel.clone()
        } else {
            replies.cancelled.clone()
        };
        self.post(text).await;
    }

    /// Tell the conversation, and the operator, that its session could not be opened.
    pub(super) async fn cannot_open(&self, error: &str) {
        self.post(format!("{}{error}", self.replies().cannot_open)).await;
        self.failed(format!("cannot open the session: {error}"));
    }

    /// Post the card of an approval request. An error says why nobody can decide.
    pub(super) async fn post_card(&self, card: &Post) -> Result<MessageRef, String> {
        let post = self.channel.send(&self.to, card);
        timed("post the approval request", post).await
    }

    /// Run `prompt` in `session` to its end, as the task of a run does. Its approvals, and the
    /// answers it goes on from, go to the worker through `updates`; `stop`, the server
    /// stopping, cancels the run, which is still read to its end.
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

    /// Summarize the earlier part of `session` to the compaction's end, as the task of
    /// `/compact` does; `stop` cancels it as it cancels a run.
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

    /// Put `ending` where the status was, or, for an answer once a card covers the status,
    /// below the card; post it on its own when no status was posted.
    pub(super) async fn end(&self, ending: Ending, status: Status) {
        let ending = match ending {
            Ending::Answer(answer) if answer.chars().count() > self.shared.long_answer_chars.get() => {
                self.attach(answer).await
            }
            ending => ending,
        };
        match (ending, status) {
            (Ending::Answer(answer), Status::Covered(posted)) => self.answer_below(answer, posted).await,
            (Ending::Answer(text) | Ending::Notice(text), Status::Latest(posted) | Status::Covered(posted)) => {
                self.replace_status(text, posted).await;
            }
            (Ending::Answer(text) | Ending::Notice(text), Status::Missing) => {
                self.post(text).await;
            }
        }
    }

    /// Post `answer`, too long to read as messages, as a Markdown file: what ends the work is
    /// then a note that says so, or the answer itself when the file could not be posted, which
    /// is reported to the operator.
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

    /// Replace the status `posted` with `text`, or post `text` when the status could not be
    /// replaced.
    async fn replace_status(&self, text: String, posted: MessageRef) {
        // Forgotten first: should the process end between the two, the status still says
        // the work goes on, as it did before statuses were kept; the other order could have
        // the next start replace this text.
        self.shared.forget_status(&self.key, &posted).await;
        let replacement = Replacement::Text(text);
        // Forgotten, the status would say the work goes on for good. An update that failed
        // after the platform took it, as one that timed out may have, shows the text twice:
        // better than never.
        if !self.replace(&posted, &replacement).await
            && let Replacement::Text(text) = replacement
        {
            self.post(text).await;
        }
    }

    /// Post `answer` below what covers the status `posted`, and have the status say so. An
    /// answer that could not be posted replaces the status instead.
    async fn answer_below(&self, answer: String, posted: MessageRef) {
        // Forgotten first, as in `replace_status`.
        self.shared.forget_status(&self.key, &posted).await;
        let message = Post::Text(answer);
        let text = if self.send(&message).await.is_some() {
            self.replies().answer_below.clone()
        } else if let Post::Text(answer) = message {
            // Not posted: the answer takes the status's place, above the card, rather than
            // nowhere.
            answer
        } else {
            unreachable!("the answer is posted as text");
        };
        self.replace(&posted, &Replacement::Text(text)).await;
    }

    pub(super) fn failed(&self, error: String) {
        self.shared.failed(Some(&self.key), error);
    }

    /// `text` as the model reads it: in a group, after its sender's name, since several
    /// people talk there.
    pub(super) async fn attributed(&self, sender: &UserId, text: &str) -> String {
        if self.key.thread.is_none() {
            return text.to_string();
        }
        let name = self.shared.name_of(self.channel.as_ref(), &self.key, sender).await;
        format!("{name}: {text}")
    }

    /// The images of `message` the model can see, fetched from the platform and fitted to the
    /// model APIs' limits, and a line for each one it cannot, which says why: one beyond
    /// [`MAX_IMAGES`], one that is not an image the APIs take, and one that could not be
    /// fetched within the outbound timeout, which is also reported to the operator.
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

    /// Show the sender that a message reached the run that is answering. A failure is
    /// reported to the operator.
    pub(super) async fn acknowledge(&self, message: &MessageRef) {
        let act = format!("acknowledge message {}", message.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.acknowledge(message))
            .await;
    }

    /// What was said before `mention`, the mention of the bot that starts the conversation's
    /// first session, as the model reads it: the first answer then knows the talk it joins.
    /// In a thread someone else started, the thread; for a mention posted in the chat itself,
    /// which starts its thread, what was said in the chat since the bot was last mentioned
    /// there, by the messages the platform keeps, not by a mark of the server's own. Nothing
    /// in a direct chat, and nothing when the platform cannot give it, which is reported.
    ///
    /// A thread is read up to now, which can be well after `mention` when the session waited
    /// for a run slot; what came after it is cut off, as it reaches the session as messages
    /// of its own. When `mention` is not among the messages read, all of them are kept.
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
        // A failure was reported; the conversation goes on without the earlier messages.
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

/// The messages of `history` before `mention`; all of them when `mention` is not among them.
fn before(mut history: Vec<Said>, mention: &MessageRef) -> Vec<Said> {
    if let Some(position) = history.iter().position(|said| said.id == mention.id) {
        history.truncate(position);
    }
    history
}

/// The messages of `history` after the latest one meant for the bot: what was said since the
/// bot was last mentioned, which that mention's conversation has not read. All of them when
/// none is meant for the bot.
fn since_last_mention(mut history: Vec<Said>) -> Vec<Said> {
    if let Some(last) = history.iter().rposition(|said| said.addressee == Addressee::Bot) {
        history.drain(..=last);
    }
    history
}

/// What the model reads of `image` when it cannot see it, and why.
fn unusable(image: &ImageRef, reason: &str) -> String {
    format!("[image {} could not be used: {reason}]", image.name)
}

/// What the model reads of `image`, attached to a message the bot does not answer, whose
/// images it does not fetch.
pub(super) fn unshown(image: &ImageRef) -> String {
    format!("[image {} not shown]", image.name)
}

/// `text` with `notes` after it, a line each.
pub(super) fn with_notes(text: &str, notes: &[String]) -> String {
    if notes.is_empty() {
        return text.to_string();
    }
    let notes = notes.join("\n");
    if text.is_empty() {
        notes
    } else {
        format!("{text}\n{notes}")
    }
}

/// What someone said without the bot answering, as the session records it: the model reads
/// it with the next prompt.
pub(super) fn said(content: String) -> CustomMessage {
    CustomMessage {
        custom_type: CustomType::new(SAID_TYPE).expect("the constant is not blank"),
        content,
        display: true,
        details: None,
    }
}
