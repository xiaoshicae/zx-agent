//! 以 JSONL 文件存放的会话：每个会话一个文件，每个工作目录一个目录；或者一个指定的文件（pi:
//! `getDefaultSessionDirPath`，以及它的会话文件的命名）。
//!
//! - `file`：一个会话文件：它的锁、读取、修复结尾与追加
//! - `test_support` 与 `tests`，只在测试时编译：会话文件的各测试共用的设施，以及存储的测试

mod file;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fs::DirEntry;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use zx_core::transcript::{
    ListedTranscript, LoadedTranscript, Transcript, TranscriptHeader, TranscriptList, TranscriptQuery, TranscriptStore,
    Unreadable,
};

use self::file::JsonlFile;
use crate::builtin::calendar::civil_from_days;
use crate::builtin::sync::lock;

/// 会话文件的扩展名。
const EXTENSION: &str = "jsonl";

/// 以 JSONL 文件存放的会话：一行头部，然后每行一条记录。新文件只有所有者能读。
///
/// 在 Unix 上，存储写入会话文件期间，从 [`create`](TranscriptStore::create) 或
/// [`open`](TranscriptStore::open) 到 [`close`](TranscriptStore::close)，文件持有排他的 `flock(2)`
/// 锁，所以在此之前再次打开该会话都会失败，无论在本进程还是其他进程；
/// 其他平台只能在同一个存储内发现第二个写入者。崩溃或写入失败可能留下不完整的最后一行：
/// 打开会话时忽略它，并在会话的其他记录检查过后、追加下一条记录之前截掉。
/// 写入失败后文件不再接受记录，并释放它的锁。
///
/// 存储在 Tokio 的阻塞线程上读取、创建与锁定文件，所以需要 Tokio 运行时。
pub struct JsonlStore {
    /// 与做文件操作的阻塞线程共享。
    layout: Arc<Layout>,
    /// 本存储正在写入的会话文件，按 ID 索引，每个都锁定到 `close` 丢弃它为止。追加把文件拿去写，
    /// 写完放回来：`None` 表示有一次追加还没结束，或者被丢弃或失败了，文件不再接受记录。
    writing: Mutex<HashMap<String, Option<JsonlFile>>>,
}

/// 会话文件在哪里。
enum Layout {
    /// `<root>/--<cwd>--/<UTC time>_<session ID>.jsonl`：每个工作目录一个目录。
    Directory(PathBuf),
    /// 一个文件，最多存放一个会话。
    File(PathBuf),
}

impl JsonlStore {
    /// 存放在 `root` 下的会话。每个工作目录在那里有自己的目录 `--<cwd>--`（`cwd` 中的分隔符换成
    /// `-`），每个会话在其中有一个文件 `<UTC time>_<session ID>.jsonl`，
    /// 这样按名字排序就是会话开始的顺序。会话 ID 可以包含 ASCII 字母、数字、`-` 与 `_`。
    ///
    /// 目录在第一个需要它的会话出现时创建，在 Unix 上只有本用户能读。
    /// 在那里找到的其他名字的文件也算会话。
    pub fn in_directory(root: impl Into<PathBuf>) -> Self {
        Self {
            layout: Arc::new(Layout::Directory(root.into())),
            writing: Mutex::default(),
        }
    }

    /// 一个会话文件 `path`：存储把会话放在该文件中；文件不存在时没有会话。创建第二个会话会失败。
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            layout: Arc::new(Layout::File(path.into())),
            writing: Mutex::default(),
        }
    }

    /// 在 `cwd` 中开始的会话存放在哪里：它们的目录，或者存储的那一个文件。
    pub fn location(&self, cwd: &Path) -> PathBuf {
        match &*self.layout {
            Layout::Directory(root) => root.join(directory_name(&cwd.display().to_string())),
            Layout::File(path) => path.clone(),
        }
    }

    /// 存放会话 `id` 的文件；存储中没有该会话时为 `None`。
    pub async fn path_of(&self, id: &str) -> Result<Option<PathBuf>> {
        let id = id.to_string();
        self.blocking(move |layout| layout.find(&id)).await
    }

    /// 在阻塞线程上运行 `work`：它读取、创建或锁定文件。
    async fn blocking<T: Send + 'static>(&self, work: impl FnOnce(&Layout) -> Result<T> + Send + 'static) -> Result<T> {
        let layout = Arc::clone(&self.layout);
        tokio::task::spawn_blocking(move || work(&layout))
            .await
            .context("reading or writing session files stopped")?
    }

    /// 把刚创建或打开的 `file` 留作本存储写入会话 `id` 的文件。存储已经在写该会话时失败。
    fn hold(&self, id: String, file: JsonlFile) -> Result<()> {
        let mut writing = lock(&self.writing);
        // 在 Unix 上，文件的锁已经拒绝了第二个写入者。
        ensure!(
            !writing.contains_key(&id),
            "session {id} is in use: this store has it open for writing"
        );
        writing.insert(id, Some(file));
        Ok(())
    }

    /// 取出会话 `id` 的文件去写记录 `seq`。会话不在写入中、`seq` 不是下一条记录的编号，或者先前的追加
    /// 还没有交还文件时失败。
    fn take(&self, id: &str, seq: u64) -> Result<JsonlFile> {
        let mut writing = lock(&self.writing);
        let held = writing
            .get_mut(id)
            .ok_or_else(|| anyhow!("session {id} is not open for writing in this store"))?;
        if let Some(file) = held {
            file.check_seq(seq)?;
        }
        held.take()
            .ok_or_else(|| anyhow!("an earlier append to session {id} failed or has not finished"))
    }
}

#[async_trait]
impl TranscriptStore for JsonlStore {
    async fn create(&self, header: &TranscriptHeader) -> Result<()> {
        let id = header.id.clone();
        let header = header.clone();
        let file = self.blocking(move |layout| layout.create(&header)).await?;
        self.hold(id, file)
    }

    async fn open(&self, id: &str) -> Result<LoadedTranscript> {
        let wanted = id.to_string();
        let (loaded, file) = self.blocking(move |layout| layout.open(&wanted)).await?;
        self.hold(id.to_string(), file)?;
        Ok(loaded)
    }

    async fn append(&self, id: &str, seq: u64, json: &str) -> Result<()> {
        let file = self.take(id, seq)?.append(json).await?;
        if let Some(held) = lock(&self.writing).get_mut(id) {
            *held = Some(file);
        }
        Ok(())
    }

    fn close(&self, id: &str) {
        let file = lock(&self.writing).remove(id);
        // 不持有表的锁：关闭文件可能要等待它的卷。
        drop(file);
    }

    async fn read(&self, id: &str) -> Result<LoadedTranscript> {
        let id = id.to_string();
        self.blocking(move |layout| layout.read(&id)).await
    }

    async fn headers(&self, query: &TranscriptQuery) -> Result<Vec<TranscriptHeader>> {
        let query = query.clone();
        self.blocking(move |layout| layout.headers(&query)).await
    }

    async fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList> {
        let query = query.clone();
        self.blocking(move |layout| layout.list(&query)).await
    }
}

impl Layout {
    /// 创建新会话的文件。在目录中时，如果那里已有以同一会话 ID 命名的文件则失败；
    /// 以其他名字放在那里的文件不会被察觉。
    fn create(&self, header: &TranscriptHeader) -> Result<JsonlFile> {
        let path = match self {
            Layout::File(path) => path.clone(),
            Layout::Directory(root) => {
                let name = file_name(header)?;
                if let Some(existing) = named_after(root, &header.id)? {
                    bail!("session {} exists already: {}", header.id, existing.display());
                }
                root.join(directory_name(&header.cwd)).join(name)
            }
        };
        JsonlFile::create(&path, header)
    }

    fn open(&self, id: &str) -> Result<(LoadedTranscript, JsonlFile)> {
        let path = self.existing(id)?;
        let (loaded, file) = JsonlFile::open(&path)?;
        holds(&path, &loaded.header, id)?;
        Ok((loaded, file))
    }

    fn read(&self, id: &str) -> Result<LoadedTranscript> {
        let path = self.existing(id)?;
        let loaded = file::read(&path)?;
        holds(&path, &loaded.header, id)?;
        Ok(loaded)
    }

    fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList> {
        let mut transcripts = Vec::new();
        let (candidates, mut unreadable) = self.candidates(query)?;
        for path in candidates {
            match listed(&path, query) {
                Ok(Some(transcript)) => transcripts.push(transcript),
                Ok(None) => {}
                Err(error) => unreadable.push(Unreadable {
                    location: path.display().to_string(),
                    error: format!("{error:#}"),
                }),
            }
        }
        Ok(TranscriptList::new(query, transcripts, unreadable))
    }

    /// `query` 要求的会话的头部，取自各文件的第一行。头部读不出的文件不是本存储能打开的会话，
    /// 所以略过；列出时会报告它。
    fn headers(&self, query: &TranscriptQuery) -> Result<Vec<TranscriptHeader>> {
        let (paths, _) = self.candidates(query)?;
        let headers = paths.iter().filter_map(|path| file::read_header(path).ok()).collect();
        Ok(query.arrange_headers(headers))
    }

    /// `query` 可能在其中找到会话的文件，以及它要查找但无法读取的目录。
    fn candidates(&self, query: &TranscriptQuery) -> Result<(Vec<PathBuf>, Vec<Unreadable>)> {
        match self {
            Layout::File(path) => Ok((if path.is_file() { vec![path.clone()] } else { Vec::new() }, Vec::new())),
            Layout::Directory(root) => {
                let directories = match &query.cwd {
                    Some(cwd) => vec![root.join(directory_name(&cwd.display().to_string()))],
                    None => directories_in(root)?,
                };
                Ok(session_files_in_each(directories))
            }
        }
    }

    /// 会话 `id` 的文件，或者说明在哪里找过的错误。
    fn existing(&self, id: &str) -> Result<PathBuf> {
        self.find(id)?.ok_or_else(|| {
            let (Layout::Directory(place) | Layout::File(place)) = self;
            anyhow!("no session {id} in {}", place.display())
        })
    }

    /// 存放会话 `id` 的文件，如果有的话。
    fn find(&self, id: &str) -> Result<Option<PathBuf>> {
        let root = match self {
            Layout::File(path) => {
                // 唯一的候选：无法读取的文件是错误，而不是不存在。
                return Ok(if path.is_file() && file::read_header(path)?.id == id {
                    Some(path.clone())
                } else {
                    None
                });
            }
            Layout::Directory(root) => root,
        };
        // 无法读取的目录里没有本存储能打开的会话；列出时会报告它。
        let (mut files, _) = session_files_in_each(directories_in(root)?);
        // 先看以该会话命名的文件，这样找到它只需读少量头部。
        files.sort_by_key(|path| !is_named_after(path, id));
        // 无法读取的文件不是该会话；列出时会报告它。
        Ok(files
            .into_iter()
            .find(|path| file::read_header(path).is_ok_and(|header| header.id == id)))
    }
}

/// 除非 `path` 中头部为 `header` 的会话就是会话 `id`，否则返回错误：文件在读取头部之后变了。
fn holds(path: &Path, header: &TranscriptHeader, id: &str) -> Result<()> {
    ensure!(
        header.id == id,
        "{} holds session {}, not {id}",
        path.display(),
        header.id
    );
    Ok(())
}

/// `root` 下直接包含的目录；`root` 不存在时没有。
fn directories_in(root: &Path) -> Result<Vec<PathBuf>> {
    Ok(entries_in(root)?
        .into_iter()
        .filter(|entry| is_a(entry, Kind::Directory))
        .map(|entry| entry.path())
        .collect())
}

/// `directory` 下直接包含的会话文件；目录不存在时没有。按会话命名的目录不是会话文件；
/// 指向不存在之处的链接也不是。
fn session_files_in(directory: &Path) -> Result<Vec<PathBuf>> {
    Ok(entries_in(directory)?
        .into_iter()
        .filter(|entry| {
            Path::new(&entry.file_name())
                .extension()
                .is_some_and(|extension| extension == EXTENSION)
        })
        .filter(|entry| is_a(entry, Kind::File))
        .map(|entry| entry.path())
        .collect())
}

/// 列出时对 `path` 中的会话显示的内容，如果 `query` 要求它的话。只有被要求的会话才会整份读取。
fn listed(path: &Path, query: &TranscriptQuery) -> Result<Option<ListedTranscript>> {
    if !query.matches(&file::read_header(path)?) {
        return Ok(None);
    }
    let transcript = Transcript::snapshot(file::read(path)?).with_context(|| path.display().to_string())?;
    Ok(Some(ListedTranscript::of(&transcript)))
}

/// `directories` 中每个目录里的会话文件，以及无法读取的目录。
fn session_files_in_each(directories: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<Unreadable>) {
    let mut files = Vec::new();
    let mut unreadable = Vec::new();
    for directory in directories {
        match session_files_in(&directory) {
            Ok(found) => files.extend(found),
            Err(error) => unreadable.push(Unreadable {
                location: directory.display().to_string(),
                error: format!("{error:#}"),
            }),
        }
    }
    (files, unreadable)
}

/// `directory` 里有什么；目录不存在时为空。
fn entries_in(directory: &Path) -> Result<Vec<DirEntry>> {
    let cannot_list = || format!("cannot list sessions in {}", directory.display());
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(cannot_list),
    };
    entries.map(|entry| entry.with_context(cannot_list)).collect()
}

/// 要求目录项是哪一类。
#[derive(Clone, Copy)]
enum Kind {
    File,
    Directory,
}

/// `entry` 是否属于 `kind`，或者是指向这一类的链接。目录会说明它的各项是什么，所以只需查找链接；
/// 无法查询的目录项两者都不算。
fn is_a(entry: &DirEntry, kind: Kind) -> bool {
    match (entry.file_type(), kind) {
        (Ok(found), Kind::File) if found.is_symlink() => entry.path().is_file(),
        (Ok(found), Kind::Directory) if found.is_symlink() => entry.path().is_dir(),
        (Ok(found), Kind::File) => found.is_file(),
        (Ok(found), Kind::Directory) => found.is_dir(),
        (Err(_), _) => false,
    }
}

/// `root` 下仅凭名字判断、以会话 `id` 命名的会话文件。无法读取的目录被跳过，与查找会话时一样。
fn named_after(root: &Path, id: &str) -> Result<Option<PathBuf>> {
    let (files, _) = session_files_in_each(directories_in(root)?);
    Ok(files.into_iter().find(|path| is_named_after(path, id)))
}

/// `path` 的文件名是否指向会话 `id`：`<id>.jsonl`，或者 [`file_name`] 给会话起的名字
/// `<UTC time>_<id>.jsonl`。
fn is_named_after(path: &Path, id: &str) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem == id || stem.split_once('_').is_some_and(|(_, named)| named == id))
}

/// `--<cwd>--`，与 pi 一样把 `cwd` 中的分隔符换成 `-`，这样一个目录存放一个工作目录的会话。
fn directory_name(cwd: &str) -> String {
    let encoded: String = cwd
        .strip_prefix(['/', '\\'])
        .unwrap_or(cwd)
        .chars()
        .map(|character| {
            if matches!(character, '/' | '\\' | ':') {
                '-'
            } else {
                character
            }
        })
        .collect();
    format!("--{encoded}--")
}

/// `<UTC time>_<session ID>.jsonl`，与 pi 的命名一样：按名字排序就是开始的顺序。ID
/// 可能指向别的文件或目录时失败。
fn file_name(header: &TranscriptHeader) -> Result<String> {
    let id = &header.id;
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "session ID {id:?} cannot name a session file: use ASCII letters, digits, `-` and `_`"
    );
    Ok(format!("{}_{id}.{EXTENSION}", utc_time(header.timestamp)))
}

/// 把自 Unix 纪元以来的 `ms` 毫秒写成 `2025-11-04T23-46-40-123Z`：UTC，文件名不能含 `:` 的地方用
/// `-`。
fn utc_time(ms: u64) -> String {
    const MS_PER_DAY: u64 = 24 * 60 * 60 * 1000;
    let (days, ms_of_day) = (ms / MS_PER_DAY, ms % MS_PER_DAY);
    let (hour, minute) = (ms_of_day / 3_600_000, ms_of_day / 60_000 % 60);
    let (second, milli) = (ms_of_day / 1000 % 60, ms_of_day % 1000);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}-{milli:03}Z")
}
