//! 会话记录存在哪里：存储接口、存储读回什么，以及列出时问什么、返回什么（pi:
//! `SessionManager.list`、`findMostRecentSession`）。

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;

use super::{Transcript, TranscriptHeader, TranscriptName};
use crate::ai::{Message, UserMessage, UserMessageKind};

/// 会话记录存在哪里，各按 ID 存放：内存（[`MemoryStore`](super::MemoryStore)）、
/// 文件（zx-app 的 `builtin::jsonl::JsonlStore`），或宿主自己的后端，例如数据库。
///
/// 存储按顺序保存每份会话记录的头部和各条记录，不解释它们：检查由 [`Transcript`] 来做，
/// 它也是 [`append`](Self::append) 与 [`close`](Self::close) 唯一的调用方。
/// [`create`](Self::create) 或 [`open`](Self::open) 成功后，调用方成为会话记录的写入者：
/// 它一次追加一条记录，并在被丢弃时调用一次 `close`；失败或被丢弃的 `create`、`open` 从不 close。
/// 一次追加失败、超时或被丢弃之后，写入者不再追加，因为存储里可能已有那条记录的一部分。实现要保证：
///
/// - `append` 在记录存好之后才返回。
/// - 会话记录已有的 `seq` 一律拒绝，从不覆盖（[`check_seq`] 拿它与下一个应有的比对），
///   所以会话记录从不分叉。
/// - 第二个写入者会失败：会话记录有写入者时 `open` 拒绝它；
///   或者改用会话记录 ID 加 `seq` 的唯一键，两个写入者中后追加同一个 `seq` 的那个失败。
/// - `create` 与 `open` 在最后一个 `.await` 之后才让调用方成为写入者，
///   这样在等待中被丢弃的调用不会留下写入者。
///
/// # 示例
///
/// 在存储里创建一份会话记录并写入，之后从同一个存储打开、接着写：
///
/// ```
/// use std::path::Path;
/// use std::sync::Arc;
///
/// use zx_ai::Message;
/// use zx_core::transcript::{MemoryStore, Transcript, TranscriptHeader, TranscriptQuery, TranscriptStore};
///
/// # #[tokio::main]
/// # async fn main() -> anyhow::Result<()> {
/// let store = Arc::new(MemoryStore::default());
/// let header = TranscriptHeader::new(Path::new("."));
/// let mut transcript = Transcript::create(store.clone(), header).await?;
/// transcript.append_message(Message::user("check the disk")).await?;
/// let id = transcript.header().id.clone();
/// // 同一时间只有一个写入者：再次打开之前先放开会话记录。
/// drop(transcript);
///
/// let continued = Transcript::open(store.clone(), &id).await?;
/// assert_eq!(continued.messages().len(), 1);
/// assert_eq!(store.list(&TranscriptQuery::default()).await?.transcripts[0].id, id);
/// # Ok(())
/// # }
/// ```
#[async_trait]
pub trait TranscriptStore: Send + Sync {
    /// 把 `header` 存为一份没有记录的新会话记录，调用方是它的写入者。已有同一 ID 的会话记录时失败。
    async fn create(&self, header: &TranscriptHeader) -> Result<()>;

    /// 读回会话记录 `id`，此后调用方是它的写入者：返回它的头部和各条记录，
    /// 供 [`Transcript::open`] 使用。没有这份会话记录，或存储知道它已有写入者时失败。
    async fn open(&self, id: &str) -> Result<LoadedTranscript>;

    /// 在会话记录 `id` 所有更早的记录之后存入记录 `seq`（其 JSON 为 `json`），存好之后才返回。
    /// 会话记录已有这个 `seq` 的记录时必须失败，而不是覆盖：否则两个写入者会让它分叉。
    async fn append(&self, id: &str, seq: u64, json: &str) -> Result<()>;

    /// 放开会话记录 `id`：它的写入者用完了。在 `Drop` 中调用，所以不等任何慢操作。
    fn close(&self, id: &str);

    /// 读取会话记录 `id` 而不成为它的写入者，另一个写入者正打开着它时也可以：得到一份快照，
    /// 供 [`Transcript::snapshot`] 使用。没有这份会话记录时失败。
    async fn read(&self, id: &str) -> Result<LoadedTranscript>;

    /// `query` 要的会话记录的头部，最近开始的在前，不超过它的上限：
    /// 供为会话记录建了索引的宿主读取，不含记录。
    /// 实现把它能读出的每个头部交给 [`TranscriptQuery::arrange_headers`] 并返回结果：
    /// 其他格式的会话记录无法打开，由这一步略去；读不出的头部由存储略去；
    /// [`list`](Self::list) 会报告这两种。默认实现读取 `list` 列出的每份会话记录；
    /// 能只读头部的存储改为只读头部。
    async fn headers(&self, query: &TranscriptQuery) -> Result<Vec<TranscriptHeader>> {
        let listed = self
            .list(&TranscriptQuery {
                limit: None,
                ..query.clone()
            })
            .await?;
        let mut headers = Vec::with_capacity(listed.transcripts.len());
        for transcript in listed.transcripts {
            // 列出之后已消失的会话记录，没有头部可给。
            if let Ok(loaded) = self.read(&transcript.id).await {
                headers.push(loaded.header);
            }
        }
        Ok(query.arrange_headers(headers))
    }

    /// `query` 要的会话记录，最近活跃的在前，不超过它的上限，按 [`TranscriptList::new`] 的排法；
    /// 整份读出会话记录来列出的用 [`TranscriptList::replay`]。正在写入的会话记录按此刻的状态列出。
    async fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList>;
}

/// 记录 `seq` 不是存储下一个期望的 `expected` 时拒绝：存储按顺序保存记录，从不覆盖。
pub fn check_seq(seq: u64, expected: u64) -> Result<()> {
    ensure!(
        seq == expected,
        "record {seq} is out of order: the store expects record {expected}"
    );
    Ok(())
}

/// 存储读回的一份会话记录，供 [`Transcript::open`] 与 [`Transcript::snapshot`] 使用。
#[derive(Clone, Debug)]
pub struct LoadedTranscript {
    pub header: TranscriptHeader,
    /// 每条记录的 JSON，按 `seq` 排序。
    pub records: Vec<String>,
    /// 存储略去的未完成尾记录的字节数，例如崩溃截断的一行；没有时为零。
    pub incomplete_tail_bytes: usize,
}

/// 列出时返回哪些会话记录。默认要所有会话记录。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptQuery {
    /// 只要在这个工作目录中开始的会话记录，
    /// 按头部记下的样子比较：[`Agent::create_session`](crate::Agent::create_session)
    /// 由给它的目录得出的绝对路径。
    pub cwd: Option<PathBuf>,
    /// 只要带有这里每个标签、且值都相同的会话记录。
    pub labels: BTreeMap<String, String>,
    /// 最多这么多份会话记录：列出时取最近活跃的，在 [`TranscriptStore::headers`] 中取最近开始的。
    pub limit: Option<usize>,
}

impl TranscriptQuery {
    /// 带 `header` 的会话记录是不是查询要的，不考虑上限。
    pub fn matches(&self, header: &TranscriptHeader) -> bool {
        self.cwd
            .as_ref()
            .is_none_or(|cwd| header.cwd == cwd.display().to_string())
            && self
                .labels
                .iter()
                .all(|(name, value)| header.labels.get(name) == Some(value))
    }

    /// 匹配且为当前格式的 `headers`，最近开始的在前，其次按 ID，不超过上限：
    /// 即 [`TranscriptStore::headers`] 返回的内容。
    /// 其他格式的会话记录（[`TranscriptHeader::check_version`]）无法打开，
    /// 所以不论存储读到了什么，这里都略去它。
    pub fn arrange_headers(&self, mut headers: Vec<TranscriptHeader>) -> Vec<TranscriptHeader> {
        headers.retain(|header| header.check_version().is_ok() && self.matches(header));
        headers.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| a.id.cmp(&b.id)));
        if let Some(limit) = self.limit {
            headers.truncate(limit);
        }
        headers
    }

    /// `transcripts`（每份都匹配），按 [`TranscriptList::new`] 给出的顺序与数量。
    fn arrange(&self, mut transcripts: Vec<ListedTranscript>) -> Vec<ListedTranscript> {
        // 最新的在前：在另一份会话记录最后一次写入的那一毫秒开始的，算较新的。
        // 剩下的平局按 ID 定，这样顺序不取决于存储给出的顺序。
        transcripts.sort_by(|a, b| {
            b.last_activity_ms
                .cmp(&a.last_activity_ms)
                .then_with(|| b.started_ms.cmp(&a.started_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(limit) = self.limit {
            transcripts.truncate(limit);
        }
        transcripts
    }
}

/// 列表中的一份会话记录（pi: `SessionInfo`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedTranscript {
    /// 头部中的 ID。
    pub id: String,
    /// 会话记录开始时的工作目录。
    pub cwd: String,
    /// 会话记录创建的时间，自 Unix 纪元起的毫秒数。
    pub started_ms: u64,
    /// 最后一条记录写入的时间；没有记录的会话记录取开始时间。
    pub last_activity_ms: u64,
    /// 模型上下文中用户消息与助手消息的条数。
    pub message_count: usize,
    /// 输入的第一条提示，保持原样。
    pub first_prompt: Option<String>,
    /// 会话记录的名称，没有起名时为 `None`。
    pub name: Option<TranscriptName>,
    /// 会话记录创建时带的标签。
    pub labels: BTreeMap<String, String>,
}

impl ListedTranscript {
    /// `transcript` 在列表中显示的内容。
    pub fn of(transcript: &Transcript) -> Self {
        let header = transcript.header();
        let first_prompt = transcript.entries().iter().find_map(|entry| {
            let message = entry.projected()?;
            match &*message {
                Message::User(UserMessage {
                    content,
                    kind: UserMessageKind::Prompt,
                    ..
                }) => Some(content.clone()),
                Message::User(_) | Message::System(_) | Message::Assistant(_) | Message::ToolResult(_) => None,
            }
        });
        Self {
            id: header.id.clone(),
            cwd: header.cwd.clone(),
            started_ms: header.timestamp,
            last_activity_ms: transcript
                .entries()
                .last()
                .map_or(header.timestamp, |entry| entry.timestamp),
            message_count: transcript
                .messages()
                .iter()
                .filter(|message| matches!(message, Message::User(_) | Message::Assistant(_)))
                .count(),
            first_prompt,
            name: transcript.name().cloned(),
            labels: header.labels.clone(),
        }
    }

    /// 列表为这份会话记录显示什么：它的名称，没有名称时显示第一条提示。
    pub fn title(&self) -> Option<&str> {
        self.name
            .as_ref()
            .map(TranscriptName::as_str)
            .or(self.first_prompt.as_deref())
    }
}

/// 存储持有、但读不出的会话记录，例如损坏的文件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    /// 存储把它放在哪里，用存储自己的说法：对文件来说是文件路径。
    pub location: String,
    /// 为什么读不出，写明位置：是要报告的完整消息。
    pub error: String,
}

/// 列出返回什么。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptList {
    /// 要的会话记录，最近活跃的在前。
    pub transcripts: Vec<ListedTranscript>,
    /// 存储在查找这些会话记录的地方找到、却读不出的东西；原样留着。
    pub unreadable: Vec<Unreadable>,
}

impl TranscriptList {
    /// `query` 要的列表，
    /// 由各自都匹配它的 `transcripts` 组成（与 [`TranscriptQuery::arrange_headers`] 不同，
    /// 这里不过滤）：最近活跃的在前，在同一时刻最后活跃的，开始得晚的在前，
    /// 数量不超过上限；`unreadable` 按位置排序，这样列表不取决于存储找到内容的顺序。
    pub fn new(query: &TranscriptQuery, transcripts: Vec<ListedTranscript>, mut unreadable: Vec<Unreadable>) -> Self {
        unreadable.sort_by(|a, b| a.location.cmp(&b.location));
        Self {
            transcripts: query.arrange(transcripts),
            unreadable,
        }
    }

    /// `query` 要的列表，由各自都匹配它的 `loaded` 会话记录组成，在阻塞线程上、
    /// 离开运行时回放成快照（[`Transcript::snapshot`]）：回放不了的进入 `unreadable`，
    /// 以它的 ID 作为位置。供整份读出会话记录来列出的存储使用。
    pub async fn replay(
        query: &TranscriptQuery,
        loaded: Vec<LoadedTranscript>,
        mut unreadable: Vec<Unreadable>,
    ) -> Result<Self> {
        let query = query.clone();
        tokio::task::spawn_blocking(move || {
            let mut transcripts = Vec::with_capacity(loaded.len());
            for transcript in loaded {
                let id = transcript.header.id.clone();
                match Transcript::snapshot(transcript) {
                    Ok(snapshot) => transcripts.push(ListedTranscript::of(&snapshot)),
                    Err(error) => unreadable.push(Unreadable {
                        error: format!("session {id}: {error:#}"),
                        location: id,
                    }),
                }
            }
            Self::new(&query, transcripts, unreadable)
        })
        .await
        .context("the replay of a listing stopped")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::transcript::TRANSCRIPT_VERSION;

    fn listed(id: &str, last_activity_ms: u64) -> ListedTranscript {
        ListedTranscript {
            id: id.into(),
            cwd: "/w".into(),
            started_ms: 0,
            last_activity_ms,
            message_count: 0,
            first_prompt: None,
            name: None,
            labels: BTreeMap::new(),
        }
    }

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn a_title_is_the_name_else_the_first_prompt() {
        let mut listed = listed("abc1", 1);
        assert_eq!(listed.title(), None);
        listed.first_prompt = Some("fix the build".into());
        assert_eq!(listed.title(), Some("fix the build"));
        listed.name = TranscriptName::new("build fix");
        assert_eq!(listed.title(), Some("build fix"));
    }

    #[test]
    fn a_query_matches_the_working_directory_and_every_label_it_names() {
        let header = TranscriptHeader {
            labels: labels(&[("tenant", "acme"), ("channel", "web")]),
            ..TranscriptHeader::new(Path::new("/w"))
        };
        let matches = |query: TranscriptQuery| query.matches(&header);

        assert!(matches(TranscriptQuery::default()));
        assert!(matches(TranscriptQuery {
            cwd: Some("/w".into()),
            labels: labels(&[("tenant", "acme")]),
            limit: Some(0),
        }));
        assert!(!matches(TranscriptQuery {
            cwd: Some("/elsewhere".into()),
            ..TranscriptQuery::default()
        }));
        for other in [
            labels(&[("tenant", "other")]),
            labels(&[("tenant", "acme"), ("team", "core")]),
        ] {
            assert!(!matches(TranscriptQuery {
                labels: other,
                ..TranscriptQuery::default()
            }));
        }
    }

    #[test]
    fn arranged_headers_leave_out_the_transcripts_of_another_format() {
        let started = |timestamp, version| TranscriptHeader {
            timestamp,
            version,
            ..TranscriptHeader::new(Path::new("/w"))
        };
        let current = started(1, TRANSCRIPT_VERSION);
        let headers = vec![
            started(3, TRANSCRIPT_VERSION + 1),
            current.clone(),
            started(2, TRANSCRIPT_VERSION - 1),
        ];
        let newest = TranscriptQuery {
            limit: Some(1),
            ..TranscriptQuery::default()
        };

        // 上限只计能打开的会话记录。
        assert_eq!(newest.arrange_headers(headers), [current]);
    }

    #[test]
    fn a_listing_is_most_recently_active_first_and_no_longer_than_the_limit() {
        let transcripts = || vec![listed("b", 1), listed("c", 3), listed("a", 1), listed("d", 2)];
        let ids = |query: TranscriptQuery| -> Vec<String> {
            query
                .arrange(transcripts())
                .into_iter()
                .map(|listed| listed.id)
                .collect()
        };

        assert_eq!(ids(TranscriptQuery::default()), ["c", "d", "a", "b"]);
        let limited = TranscriptQuery {
            limit: Some(2),
            ..TranscriptQuery::default()
        };
        assert_eq!(ids(limited), ["c", "d"]);
    }

    #[test]
    fn of_transcripts_last_active_at_the_same_moment_the_one_started_later_comes_first() {
        // 在另一份会话记录最后一次写入的那一毫秒开始的，算较新的。
        let older = ListedTranscript {
            started_ms: 1,
            ..listed("a", 5)
        };
        let newer = ListedTranscript {
            started_ms: 5,
            ..listed("z", 5)
        };

        let arranged = TranscriptQuery::default().arrange(vec![older, newer]);

        let ids: Vec<&str> = arranged.iter().map(|listed| listed.id.as_str()).collect();
        assert_eq!(ids, ["z", "a"]);
    }
}
