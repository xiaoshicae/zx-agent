//! 测试的会话从哪里来、保存在哪里。每个测试会话都由 agent 创建或打开，
//! 与宿主的会话一样（[`Start`]）；有历史的会话是一个 [`Seed`]，
//! 由测试先通过保存它的存储写入（在内存里或会话文件里），包括只有内核才会在运行中写的记录。
//! [`TestStore`] 把会话的记录交给测试选定的函数，例如 [`refuse_every_record`]。

use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use zx_agent::SessionOptions;
use zx_agent::ai::Message;
use zx_agent::builtin::jsonl::JsonlStore;
use zx_agent::transcript::{
    Entry, LoadedTranscript, MemoryStore, ToolCallStartedEntry, Transcript, TranscriptHeader, TranscriptList,
    TranscriptQuery, TranscriptStore,
};
use zx_util::time::now_ms;

/// 在当前目录中工作的新会话的头部。
pub fn header() -> TranscriptHeader {
    header_in(Path::new("."))
}

/// 在 `cwd` 中工作的新会话的头部。
pub fn header_in(cwd: &Path) -> TranscriptHeader {
    TranscriptHeader::new(cwd)
}

/// [`RunnerSetup`](crate::RunnerSetup) 的运行所用的会话。agent 像为宿主那样得到它：创建一个新会话，
/// 或打开测试先写好的会话。
pub enum Start {
    /// 一个新会话，由 agent 以这些选项在它的存储中创建（即设置中的 `config.store`，
    /// 除非测试另行设置，否则在内存中）。
    New(SessionOptions),
    /// 测试写入 `store` 的会话 `id`；agent 在那里打开它。[`Seed`] 可以转换为它。
    Open {
        /// 会话保存的位置：agent 的存储。
        store: Arc<dyn TranscriptStore>,
        /// 会话的 ID。
        id: String,
    },
}

impl Default for Start {
    /// 在当前目录中工作的新会话。
    fn default() -> Self {
        Start::New(SessionOptions::new("."))
    }
}

impl Start {
    /// 在当前目录中工作的新会话，其记录交给 `append`，例如 [`refuse_every_record`]
    /// 或把记录转交出去的函数；由 [`TestStore`] 保存。
    pub fn with_records(append: impl Fn(u64, &str) -> anyhow::Result<()> + Send + Sync + 'static) -> Self {
        let header = header();
        let id = header.id.clone();
        let loaded = LoadedTranscript {
            header,
            records: Vec::new(),
            incomplete_tail_bytes: 0,
        };
        Start::Open {
            store: Arc::new(TestStore::holding(loaded, append)),
            id,
        }
    }
}

impl From<Seed> for Start {
    /// `seed` 写入的会话，seed 释放它之后由 agent 打开。
    fn from(seed: Seed) -> Self {
        let Seed { store, transcript } = seed;
        let id = transcript.header().id.clone();
        // 会话只有一个写入者：seed 的写入者离开后，agent 的才进来。
        drop(transcript);
        Start::Open { store, id }
    }
}

/// 测试在运行之前通过保存它的存储写入的会话，就像宿主的运行写下的那样。它解引用为自己的
/// [`Transcript`]，供追加与读取。交给 [`RunnerSetup::session`](crate::RunnerSetup::session)（用
/// `into()`）时，它释放会话，随后 agent 在那个存储中打开它。
pub struct Seed {
    store: Arc<dyn TranscriptStore>,
    transcript: Transcript,
}

impl Seed {
    /// 头部为 `header`、保存在内存中的新会话。
    pub async fn in_memory(header: TranscriptHeader) -> Self {
        Self::create(Arc::new(MemoryStore::default()), header)
            .await
            .expect("a new store in memory takes a session of the current format")
    }

    /// `store` 中头部为 `header` 的新会话。
    async fn create(store: Arc<dyn TranscriptStore>, header: TranscriptHeader) -> anyhow::Result<Self> {
        let transcript = Transcript::create(Arc::clone(&store), header).await?;
        Ok(Self { store, transcript })
    }

    /// 通过保存会话的存储把 `entry` 作为一条记录追加，就像刚写完它就停下的运行留下的那样：
    /// 用于只有内核才会写的记录，例如工具调用或摘要的开始记录。随后从存储重新打开会话，
    /// 存储会像检查它打开的会话的每条记录那样检查这条记录；出错时说明存储或那项检查为什么拒绝它。
    pub async fn append_record(&mut self, entry: Entry) -> anyhow::Result<()> {
        let id = self.transcript.header().id.clone();
        let json = serde_json::to_string(&entry)?;
        // 会话唯一的写入者先离开，这样存储才会接受来自这里的记录。
        let header = self.transcript.header().clone();
        drop(std::mem::replace(&mut self.transcript, Transcript::in_memory(header)));
        let loaded = self.store.open(&id).await?;
        let seq = u64::try_from(loaded.records.len())? + 1;
        let appended = self.store.append(&id, seq, &json).await;
        self.store.close(&id);
        appended?;
        self.transcript = Transcript::open(Arc::clone(&self.store), &id).await?;
        Ok(())
    }

    /// 追加一条足够长、值得摘要的消息，就像长对话中较早的一个回合；返回它的条目 ID，摘要会引用它。
    pub async fn append_old_observation(&mut self) -> String {
        self.transcript
            .append_message(Message::user("observed ".repeat(600)))
            .await
            .expect("the session takes the message")
    }

    /// 在会话的最后一条记录之后，像 [`append_record`](Self::append_record) 那样记录对 `tool_name`
    /// 的调用 `tool_call_id` 已开始：这是内核在执行有副作用的调用之前写的内容，
    /// 也是调用执行期间崩溃的运行留下的内容。
    pub async fn record_tool_call_started(&mut self, tool_call_id: &str, tool_name: &str) -> anyhow::Result<()> {
        let entry = Entry::ToolCallStarted(ToolCallStartedEntry {
            id: format!("started-{tool_call_id}"),
            parent_id: self.transcript.leaf_id().map(String::from),
            timestamp: now_ms(),
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
        });
        self.append_record(entry).await
    }
}

impl Deref for Seed {
    type Target = Transcript;

    fn deref(&self) -> &Transcript {
        &self.transcript
    }
}

impl DerefMut for Seed {
    fn deref_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }
}

/// 内存中的一个会话，有一条值得摘要的旧消息和一条近期输入；返回旧消息的条目 ID。
pub async fn seeded_session() -> (Seed, String) {
    let mut seed = Seed::in_memory(header()).await;
    let old = seed.append_old_observation().await;
    seed.append_message(Message::user("most recent input")).await.unwrap();
    (seed, old)
}

/// 在文件 `path` 中、头部为 `header` 的新会话，通过只管这一个文件的存储创建。
pub async fn create_session_file(path: &Path, header: TranscriptHeader) -> anyhow::Result<Seed> {
    Seed::create(Arc::new(JsonlStore::file(path)), header).await
}

/// 文件 `path` 中的会话，通过只管这一个文件的存储打开以追加。
pub async fn open_session_file(path: &Path) -> anyhow::Result<Seed> {
    let id = read_session_file(path)?.header().id.clone();
    let store: Arc<dyn TranscriptStore> = Arc::new(JsonlStore::file(path));
    let transcript = Transcript::open(Arc::clone(&store), &id).await?;
    Ok(Seed { store, transcript })
}

/// 文件 `path` 中会话的快照：当场读出的头部与完整的行，这样不能等待存储的回调也能读取它。
pub fn read_session_file(path: &Path) -> anyhow::Result<Transcript> {
    let text = std::fs::read_to_string(path)?;
    let mut lines = text.lines();
    let header = serde_json::from_str(lines.next().unwrap_or_default())?;
    Transcript::snapshot(LoadedTranscript {
        header,
        records: lines.map(str::to_string).collect(),
        incomplete_tail_bytes: 0,
    })
}

/// 拒绝每条记录，就像不再接受写入的数据库：交给 [`Start::with_records`] 时，
/// 它构造的会话会在尝试写入的操作结束时自行关闭。
pub fn refuse_every_record(_seq: u64, _json: &str) -> anyhow::Result<()> {
    anyhow::bail!("the database is read-only")
}

/// 只有一个会话的存储，其记录交给测试给出的函数，例如 [`refuse_every_record`]，
/// 或把记录发到测试会读回的表里的函数。agent 用测试给的记录打开该会话一次；存储自己什么都不保存，
/// 所以不列出任何会话，也不读回任何会话。
pub struct TestStore {
    loaded: LoadedTranscript,
    /// 会话是否已被打开（只会打开一次）。
    opened: AtomicBool,
    append: Append,
}

/// [`TestStore`] 拿到每条记录的 `seq` 与 JSON 后如何处理。
type Append = Box<dyn Fn(u64, &str) -> anyhow::Result<()> + Send + Sync>;

impl TestStore {
    /// 会话 `loaded` 的存储，此后其记录交给 `append`。
    pub fn holding(
        loaded: LoadedTranscript,
        append: impl Fn(u64, &str) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            loaded,
            opened: AtomicBool::new(false),
            append: Box::new(append),
        }
    }

    /// 除非 `id` 正是本存储保存的会话，否则返回错误。
    fn holds(&self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(id == self.loaded.header.id, "no session {id} in the store");
        Ok(())
    }
}

#[async_trait]
impl TranscriptStore for TestStore {
    async fn create(&self, header: &TranscriptHeader) -> anyhow::Result<()> {
        anyhow::bail!(
            "session {} cannot be created: the store holds session {} only",
            header.id,
            self.loaded.header.id
        )
    }

    async fn open(&self, id: &str) -> anyhow::Result<LoadedTranscript> {
        self.holds(id)?;
        anyhow::ensure!(
            !self.opened.swap(true, Ordering::SeqCst),
            "session {id} was opened already: the store opens it once"
        );
        Ok(self.loaded.clone())
    }

    async fn append(&self, id: &str, seq: u64, json: &str) -> anyhow::Result<()> {
        self.holds(id)?;
        (self.append)(seq, json)
    }

    fn close(&self, _id: &str) {}

    async fn read(&self, id: &str) -> anyhow::Result<LoadedTranscript> {
        anyhow::bail!("the records of session {id} are where the test sent them, not in the store")
    }

    async fn list(&self, query: &TranscriptQuery) -> anyhow::Result<TranscriptList> {
        Ok(TranscriptList::new(query, Vec::new(), Vec::new()))
    }
}
