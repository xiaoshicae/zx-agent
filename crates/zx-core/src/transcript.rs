//! 一次对话的只追加记录树及其投影（pi: coding-agent 的 `SessionManager`）。
//!
//! 每次改动都追加一个条目，已存储的条目从不改写。条目指向父条目，所以会话记录是一棵树，
//! “叶子”指针选定当前分支。模型看到的消息是这条分支的投影：上下文修正可以省略或替换先前的消息，
//! 而不碰存储的历史，历史留作审计。
//!
//! [`TranscriptStore`] 按 ID 保存会话记录：内存（[`MemoryStore`]）、
//! 文件（zx-app 的 `builtin::jsonl::JsonlStore`），或宿主选用的后端。
//! 只读写当前格式 [`TRANSCRIPT_VERSION`]。
//!
//! - `entry`：头部与树的条目
//! - `store`：会话记录存在哪里、存储读回什么、列出时问什么和返回什么
//! - `memory`：内核自带的内存存储
//! - `projection`：一条分支投影给模型的消息
//! - `compaction`：摘要包含什么，以及摘要的各条记录与它们遵守的规则
//! - `request`：请求配置的变化与每次请求的检查点
//! - `recovery`：有副作用的调用的开始记录，以及中断的运行留下的没有结果的调用
//! - `name`：会话记录的名称，记在 `name` 记录里
//! - `test_support` 与 `tests`，只在测试时编译：会话记录的单元测试共用的部分，以及会话记录的测试

mod compaction;
mod entry;
mod memory;
mod name;
mod projection;
mod recovery;
mod request;
mod store;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

pub use self::compaction::{
    CompactionEntry, CompactionFailedEntry, CompactionStartedEntry, CompactionSummary, MAX_SUMMARY_BYTES,
    MAX_SUMMARY_STATEMENTS, SummarizedBy, SummaryFact,
};
pub(crate) use self::compaction::{CompactionPlan, summary_input, summary_messages};
pub use self::entry::{
    ContextEditEntry, CustomEntry, CustomMessage, CustomMessageEntry, CustomType, Entry, EntryKind, MessageEntry,
    TranscriptHeader,
};
pub use self::memory::MemoryStore;
pub use self::name::{NameEntry, TranscriptName};
pub use self::projection::ProjectedMessage;
use self::projection::drop_details;
pub(crate) use self::projection::{as_text, images_of, replace_text};
pub use self::recovery::{InterruptedToolCall, StartRecord, ToolCallStartedEntry};
pub use self::request::{RequestConfig, RequestConfigEntry, RequestSource, RequestStartedEntry};
pub use self::store::{
    ListedTranscript, LoadedTranscript, TranscriptList, TranscriptQuery, TranscriptStore, Unreadable, check_seq,
};
#[cfg(test)]
pub(crate) use self::test_support::{FailingSink, TestStore};
use crate::ai::{Message, UserMessageKind};
use crate::time::now_ms;

/// 会话记录的格式：写进每个新头部，目前也是创建、加载或读取会话记录时唯一允许的版本；
/// 其他版本的会话记录一律拒绝（[`TranscriptHeader::check_version`]）。
///
/// 格式变化时提高这个数字，由记录还原请求的方式变化时也提高。新版本替换旧版本，
/// 不提供读取旧版本的办法；从什么时候起也要读取旧版本，见 `docs/ROADMAP.md`。
pub const TRANSCRIPT_VERSION: u32 = 18;

/// 一次追加最多等它的存储多久，例如数据库不再应答时。写文件的追加远在这之前就完成；
/// 追加超时后与失败后一样不再写入。
const APPEND_TIMEOUT: Duration = Duration::from_secs(30);

/// 会话记录为什么不再写入，之后每次追加的报错都这样说。它的所有者放开它，再从存储重新打开，
/// 存储里有已经记下的内容。
#[derive(Debug, thiserror::Error)]
enum WritesStopped {
    /// 一次追加在等存储时被丢弃，所以存储里可能有、也可能没有这条记录。
    #[error("an earlier append was interrupted before its store answered, so its outcome is unknown")]
    Interrupted,
    /// 一次追加没有在这段时间内完成；结果未知，同上。
    #[error("an earlier append did not finish within {0:?}, so its outcome is unknown")]
    TimedOut(Duration),
    /// 一次追加因这个错误失败。
    #[error("an earlier write failed: {0}")]
    Failed(String),
    /// 会话记录是快照（[`Transcript::snapshot`]），从不写入。
    #[error("it was read as a snapshot, which is read-only")]
    ReadOnly,
}

/// `message` 是否为提示：人发来的，或钩子代替人要求的。
fn is_prompt(message: &Message) -> bool {
    message.user_kind() == Some(UserMessageKind::Prompt)
}

/// 已存储的会话记录的写入者：存储，以及会话记录在其中的 ID。
/// 丢弃它就放开这份会话记录（[`TranscriptStore::close`]）；打开在存储应答之后失败或被丢弃时也一样。
struct Writer {
    store: Arc<dyn TranscriptStore>,
    id: String,
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.store.close(&self.id);
    }
}

/// 一棵记录树，保存在内存里；除非它是 [`in_memory`](Self::in_memory) 或
/// [`snapshot`](Self::snapshot)，也保存在一个 [`TranscriptStore`] 里。
///
/// 写入的方法是 `async` 的：每个都等存储存好条目，然后才改内存。一次写入失败后，
/// 之后的每次追加都失败、不写入；一次追加超时或它的 future 被丢弃后也一样，因为它的结果未知。
/// 失败的写入可能留下半条记录；在那里停下，它就一直是最后一条，文件在会话记录再次打开时修复它。
/// 会话记录在被丢弃之前是它的各条记录唯一的写入者。追加用 Tokio 的计时器等待，
/// 所以需要开启了 time 的 Tokio 运行时。
pub struct Transcript {
    writer: Option<Writer>,
    /// 这份会话记录不再写入的原因；仍可写入时为 `None`。
    stopped: Option<WritesStopped>,
    append_timeout: Duration,
    header: TranscriptHeader,
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
    /// 按位置给出每个条目处生效的请求配置的位置：它所在分支上最近的那个，包括它自己。
    request_configs: Vec<Option<usize>>,
    leaf: Option<String>,
    incomplete_tail_bytes: usize,
}

impl Transcript {
    /// 只保存在内存里的会话记录：没有存储保存它，所以无法列出它，也无法再次打开。
    pub fn in_memory(header: TranscriptHeader) -> Self {
        Self {
            writer: None,
            stopped: None,
            append_timeout: APPEND_TIMEOUT,
            header,
            entries: Vec::new(),
            index: HashMap::new(),
            request_configs: Vec::new(),
            leaf: None,
            incomplete_tail_bytes: 0,
        }
    }

    /// 带 `header` 的新会话记录，从现在起由 `store` 保存，
    /// 这份会话记录是它的写入者（[`TranscriptStore::create`]）。
    /// `header` 是其他格式时失败（[`TranscriptHeader::check_version`]），此时什么都不存储。
    pub async fn create(store: Arc<dyn TranscriptStore>, header: TranscriptHeader) -> Result<Self> {
        header.check_version()?;
        store.create(&header).await?;
        Ok(Self::writing_to(store, header))
    }

    /// `store` 保存的会话记录 `id`，从现在起这份会话记录是它的写入者（[`TranscriptStore::open`]），
    /// 在阻塞线程上重建：检查格式版本（必须是 [`TRANSCRIPT_VERSION`]）与每条记录。
    /// 叶子是最后一个条目。
    ///
    /// 最后一次写入时崩溃可能留下不完整的最后一条记录，
    /// 存储会略过它（[`Transcript::incomplete_tail_bytes`]）；其他地方的损坏都是错误，
    /// 存储的会话记录保持不变。出错时，以及这次调用被丢弃时，
    /// 会话记录都不会留下写入者（做法见 [`TranscriptStore`]）。
    pub async fn open(store: Arc<dyn TranscriptStore>, id: &str) -> Result<Self> {
        let loaded = store.open(id).await?;
        // 从存储应答起就持有，这样这次调用无论从哪里退出都会放开会话记录。
        let writer = Writer {
            store,
            id: id.to_string(),
        };
        let mut transcript = tokio::task::spawn_blocking(move || Self::replay(loaded))
            .await
            .context("reading the session stopped")??;
        transcript.writer = Some(writer);
        Ok(transcript)
    }

    /// 用来读、不用来写的已存储会话记录：[`TranscriptStore::read`] 返回的内容，
    /// 也可以是别的写入者正在写的会话记录。检查方式同 [`Transcript::open`]；对快照的每次追加都失
    /// 败。
    pub fn snapshot(loaded: LoadedTranscript) -> Result<Self> {
        let mut transcript = Self::replay(loaded)?;
        transcript.stopped = Some(WritesStopped::ReadOnly);
        Ok(transcript)
    }

    /// 带 `header` 的会话记录，`store` 已经创建了它，从现在起由这份会话记录写入。
    fn writing_to(store: Arc<dyn TranscriptStore>, header: TranscriptHeader) -> Self {
        let writer = Writer {
            store,
            id: header.id.clone(),
        };
        Self {
            writer: Some(writer),
            ..Self::in_memory(header)
        }
    }

    fn replay(loaded: LoadedTranscript) -> Result<Self> {
        let LoadedTranscript {
            header,
            records,
            incomplete_tail_bytes,
        } = loaded;
        header.check_version()?;
        let mut transcript = Self::in_memory(header);
        for (position, record) in (1..).zip(&records) {
            let entry: Entry = serde_json::from_str(record).with_context(|| format!("record {position}"))?;
            transcript
                .validate_entry(&entry)
                .with_context(|| format!("record {position}"))?;
            transcript.insert(entry);
        }
        transcript.incomplete_tail_bytes = incomplete_tail_bytes;
        Ok(transcript)
    }

    /// 是否有一次追加失败、超时或被中断，以致这份此前一直在写的会话记录与存储不再一致。快照从没写
    /// 过，不算。
    pub(crate) fn lost_its_store(&self) -> bool {
        match self.stopped {
            Some(WritesStopped::Interrupted | WritesStopped::TimedOut(_) | WritesStopped::Failed(_)) => true,
            Some(WritesStopped::ReadOnly) | None => false,
        }
    }

    /// 测试存储把每条记录写到 `sink` 的会话记录（[`TestStore::sink`]），测试借此让写入失败。
    /// 头部不写入。
    #[cfg(test)]
    pub(crate) fn with_sink(header: TranscriptHeader, sink: Box<dyn std::io::Write + Send + Sync>) -> Self {
        Self::writing_to(Arc::new(TestStore::sink(sink)), header)
    }

    /// 创建会话记录时的头部。
    pub fn header(&self) -> &TranscriptHeader {
        &self.header
    }

    /// 加载会话记录时，
    /// 存储略过的不完整最后一条记录的字节数（[`LoadedTranscript::incomplete_tail_bytes`]）；
    /// 没有时为零。
    pub fn incomplete_tail_bytes(&self) -> usize {
        self.incomplete_tail_bytes
    }

    /// 按追加顺序排列的所有条目，包括所有分支。
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// ID 为 `id` 的条目，在任一分支上。
    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.index.get(id).map(|&i| &self.entries[i])
    }

    /// 在树中的当前位置；第一个条目之前为 `None`。
    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf.as_deref()
    }

    /// 把一条消息作为叶子的子条目追加，并让它成为叶子。返回它的 ID。
    pub async fn append_message(&mut self, message: Message) -> Result<String> {
        self.append_message_from(message, None).await
    }

    /// 像 [`Self::append_message`] 一样追加 `message`，并带上 `actor`：发送它的人，
    /// 按宿主对其用户的称呼。只有人的输入有发送者：其他消息带发送者是错误，什么都不写入。
    pub async fn append_message_from(&mut self, message: Message, actor: Option<String>) -> Result<String> {
        self.append(EntryKind::Message(MessageEntry { message, actor })).await
    }

    /// 当前分支最新输入的发送者：与最后一条提示一起记下的发送者，提示即人发来的消息或钩子要求的消
    /// 息。那条消息没有写明发送者时，以及分支上没有提示时，为 `None`。
    pub fn latest_actor(&self) -> Option<&str> {
        self.ancestors(self.leaf.as_deref())
            .find_map(|entry| match &entry.kind {
                EntryKind::Message(entry) if is_prompt(&entry.message) => Some(entry.actor.as_deref()),
                _ => None,
            })?
    }

    /// 省略（`None`）或替换当前分支上一条消息的文本，只影响以后的模型上下文。
    /// 目标在存储里保留原始内容。不能直接修正 system 消息和合成的摘要消息。修正一条被摘要读过的记
    /// 录，等于更正了它的依据：这份摘要随即整体失效，原始记录重新投影。
    pub async fn append_context_edit(&mut self, target_id: &str, replacement: Option<String>) -> Result<String> {
        self.append(EntryKind::ContextEdit(ContextEditEntry {
            target_id: target_id.to_string(),
            replacement,
        }))
        .await
    }

    /// 记录扩展的状态，它不会到达模型（pi: `appendEntry`）。
    pub async fn append_custom_entry(&mut self, custom_type: CustomType, data: serde_json::Value) -> Result<String> {
        self.append(EntryKind::Custom(CustomEntry { custom_type, data })).await
    }

    /// 记录一条来自扩展的消息，模型从此把它当作用户消息看到（pi: `sendMessage`）。
    pub async fn append_custom_message(&mut self, message: CustomMessage) -> Result<String> {
        self.append(EntryKind::CustomMessage(CustomMessageEntry { message }))
            .await
    }

    /// 每条记录在追加时与加载会话记录时都遵守的规则。
    fn validate_entry(&self, entry: &Entry) -> Result<()> {
        let Entry {
            id,
            parent_id,
            timestamp: _,
            kind,
        } = entry;
        ensure!(!id.is_empty(), "an entry has an empty ID");
        ensure!(!self.index.contains_key(id), "duplicate entry ID {id:?}");
        let parent = parent_id.as_deref();
        if let Some(parent) = parent {
            ensure!(self.index.contains_key(parent), "entry parent {parent:?} not found");
        }
        match kind {
            EntryKind::Message(message) => ensure!(
                message.actor.is_none() || is_prompt(&message.message),
                "entry {id}: only a person's input names an actor"
            ),
            // 名称与自定义类型由各自的类型保证有效，无论是追加的还是加载的。
            EntryKind::Name(_) | EntryKind::Custom(_) | EntryKind::CustomMessage(_) => {}
            EntryKind::ContextEdit(edit) => self.validate_context_edit(parent, edit)?,
            EntryKind::CompactionStarted(started) => self.validate_compaction_start(id, parent, started)?,
            EntryKind::Compaction(done) => self.validate_compaction(parent, done)?,
            EntryKind::CompactionFailed(failed) => self.validate_compaction_failure(parent, failed)?,
            EntryKind::RequestConfig(config) => Self::validate_request_config(id, config)?,
            EntryKind::RequestStarted(started) => self.validate_request_start(parent, started)?,
            EntryKind::ToolCallStarted(start) => self.validate_tool_call_start(parent, start)?,
        }
        Ok(())
    }

    /// 修正在追加时与加载会话记录时遵守的规则：它指向自己分支上更早的一条消息，
    /// 并且这条消息允许修正（[`context_edit_refusal`]）。
    fn validate_context_edit(&self, parent: Option<&str>, edit: &ContextEditEntry) -> Result<()> {
        let target = edit.target_id.as_str();
        match self.get(target).map(|entry| &entry.kind) {
            Some(EntryKind::Message(entry)) => {
                if let Some(reason) = context_edit_refusal(&entry.message, edit.replacement.as_deref()) {
                    bail!("entry {target} {reason}");
                }
            }
            // 自定义消息对模型来说是一条用户消息，修正方式也与用户消息相同。
            Some(EntryKind::CustomMessage(_)) => {}
            Some(
                EntryKind::ContextEdit(_)
                | EntryKind::CompactionStarted(_)
                | EntryKind::Compaction(_)
                | EntryKind::CompactionFailed(_)
                | EntryKind::RequestConfig(_)
                | EntryKind::RequestStarted(_)
                | EntryKind::ToolCallStarted(_)
                | EntryKind::Custom(_)
                | EntryKind::Name(_),
            ) => bail!("entry {target} is not a message"),
            None => bail!("entry {target} not found"),
        }
        ensure!(
            self.ancestors(parent).any(|entry| entry.id == target),
            "entry {target} is not on the edit's branch"
        );
        Ok(())
    }

    /// 把叶子移到条目 `id`，下一次追加从那里开始一条新分支；
    /// `id` 为 `None` 时移到第一个条目之前（pi: `resetLeaf`），这时投影为空，下一次追加是新的根。
    /// 只移动指针；下一次追加之前什么都不写。没有条目 `id` 时失败。
    pub fn branch(&mut self, id: Option<&str>) -> Result<()> {
        if let Some(id) = id
            && !self.index.contains_key(id)
        {
            bail!("entry {id} not found");
        }
        self.leaf = id.map(str::to_string);
        Ok(())
    }

    /// 接续这份会话记录某条分支的新会话记录的头部，供 [`Transcript::copy_branch`] 使用：
    /// 新的 ID 与开始时间、给定的工作目录、这份会话记录的标签，`forked_from` 为这份会话记录。
    pub fn fork_header(&self, cwd: &Path) -> TranscriptHeader {
        TranscriptHeader {
            forked_from: Some(self.header.id.clone()),
            labels: self.header.labels.clone(),
            ..TranscriptHeader::new(cwd)
        }
    }

    /// 原样追加 `source` 从根到 `leaf` 的条目：ID、父条目、时间戳与内容都相同，
    /// 所以这条分支的投影、摘要与请求审计都随之带过来。返回复制了多少个条目。
    /// 这份会话记录已有条目，或 `leaf` 不在 `source` 中时，失败且不写入。追加失败后不再写入，
    /// 与任何追加一样。
    ///
    /// 分支以没有结果的调用结尾时（例如结束在发出这些调用的回答上），
    /// `source` 在 `leaf` 之后记为已开始的每个调用，都在副本里得到一条自己的开始记录：
    /// 副本对这些调用的说法，与 `source` 回到 `leaf` 后的说法相同，即它们已经开始。
    pub async fn copy_branch(&mut self, source: &Self, leaf: &str) -> Result<usize> {
        if !self.entries.is_empty() {
            bail!("a branch can only be copied into an empty session");
        }
        if source.get(leaf).is_none() {
            bail!("entry {leaf} not found");
        }
        let path = source.branch_path_from(Some(leaf));
        for entry in &path {
            self.append_entry((*entry).clone()).await?;
        }
        // 同样的调用、同样的顺序、属于同样的条目：两份会话记录只在各自对调用开始的了解上可能不同。
        let known = source.interrupted_tool_calls_at(Some(leaf));
        for (known, copied) in known.into_iter().zip(self.interrupted_tool_calls()) {
            if known.start == StartRecord::Present && copied.start == StartRecord::Absent {
                self.append_tool_call_started(&known.tool_call_id, &known.tool_name)
                    .await?;
            }
        }
        Ok(path.len())
    }

    /// 从根到叶子的条目。
    pub fn branch_path(&self) -> Vec<&Entry> {
        self.branch_path_from(self.leaf.as_deref())
    }

    /// 以 `leaf` 结尾的分支，从根到 `leaf`。
    fn branch_path_from(&self, leaf: Option<&str>) -> Vec<&Entry> {
        let mut path: Vec<&Entry> = self.ancestors(leaf).collect();
        path.reverse();
        path
    }

    /// 以 `leaf` 结尾的分支，向上遍历：`leaf` 在前，根在最后。
    fn ancestors(&self, leaf: Option<&str>) -> impl Iterator<Item = &Entry> {
        std::iter::successors(leaf.and_then(|id| self.get(id)), |entry| {
            entry.parent_id.as_deref().and_then(|id| self.get(id))
        })
    }

    /// 把 `kind` 作为叶子的子条目追加，并让它成为叶子。返回它的 ID。
    async fn append(&mut self, kind: EntryKind) -> Result<String> {
        self.append_entry(Entry {
            id: self.new_id(),
            parent_id: self.leaf.clone(),
            timestamp: now_ms(),
            kind,
        })
        .await
    }

    async fn append_entry(&mut self, entry: Entry) -> Result<String> {
        self.validate_entry(&entry)?;
        if let Some(reason) = &self.stopped {
            // 在半条记录之后追加，会把下一个条目粘在它后面，
            // 使可修复的尾部变成会话记录中间的一条损坏记录。
            bail!("the session is no longer written: {reason}");
        }
        if let Some(writer) = &self.writer {
            // 先存储再更新内存：存储里没有的条目绝不能成为之后条目的父条目。
            let json = serde_json::to_string(&entry)?;
            // 写入不限制值的嵌套深度，读取却有限制：读不回来的记录会让整份会话记录无法读取。
            serde_json::from_str::<Entry>(&json).context("the entry could not be read back")?;
            let seq = u64::try_from(self.entries.len())? + 1;
            // 存储应答之前，结果未知。如果这个 future 在等待时被丢弃，原因保留，之后不再写入。
            self.stopped = Some(WritesStopped::Interrupted);
            let appended = writer.store.append(&writer.id, seq, &json);
            match tokio::time::timeout(self.append_timeout, appended).await {
                Ok(Ok(())) => self.stopped = None,
                Ok(Err(error)) => {
                    self.stopped = Some(WritesStopped::Failed(format!("{error:#}")));
                    return Err(error);
                }
                Err(_) => {
                    let timeout = self.append_timeout;
                    self.stopped = Some(WritesStopped::TimedOut(timeout));
                    bail!("the session store did not answer within {timeout:?}");
                }
            }
        }
        let id = entry.id.clone();
        self.insert(entry);
        Ok(id)
    }

    fn insert(&mut self, entry: Entry) {
        // 请求配置从它自己的条目起生效；其他条目继承父条目的。
        let request_config = if matches!(entry.kind, EntryKind::RequestConfig(_)) {
            Some(self.entries.len())
        } else {
            entry
                .parent_id
                .as_ref()
                .and_then(|id| self.index.get(id))
                .and_then(|&parent| self.request_configs[parent])
        };
        self.request_configs.push(request_config);
        let id = entry.id.clone();
        self.index.insert(id.clone(), self.entries.len());
        self.entries.push(entry);
        self.leaf = Some(id);
    }

    /// 与 pi 一样的短 ID：8 个十六进制字符，检查过不重复。
    fn new_id(&self) -> String {
        loop {
            let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
            if !self.index.contains_key(&id) {
                return id;
            }
        }
    }
}

/// 上下文修正为什么不能把 `message` 改成 `replacement`（为 `None` 时为什么不能省略它）；
/// 允许时返回 `None`。system 消息从不修正：提示词的变化是新的 system 消息。
/// 文本替换不抹掉工具调用，否则它们的结果会失去对应的调用。
///
/// 会话记录对它记录或加载的每个修正应用这条规则，钩子链在记录任何修正之前对整组修正计划应用它，
/// 所以两者拒绝的修正相同。
pub(crate) fn context_edit_refusal(message: &Message, replacement: Option<&str>) -> Option<&'static str> {
    match message {
        Message::System(_) => Some("is a system message; record prompt changes as new system messages"),
        Message::Assistant(answer) if replacement.is_some() && answer.tool_calls().next().is_some() => {
            Some("has tool calls, which a text replacement would erase")
        }
        Message::Assistant(_) | Message::User(_) | Message::ToolResult(_) => None,
    }
}
