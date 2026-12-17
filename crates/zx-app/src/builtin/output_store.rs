//! 持久保存、有上限的工具结果，以及只按 UUID 翻页的工具。
//!
//! 落盘钩子保存的是脱敏之后剩下的内容：无论怎样注册，它都在存储层级、脱敏之后运行。
//! 保存的文本是工具已经限长的结果，不是被该工具自身截断丢掉的数据。结果保留
//! [`OutputStoreConfig::max_age`]：每个会话的钩子在第一次保存结果之前删除更旧的结果。保存失败时，
//! 结果留在原处：存储是一种优化，不是过滤器。
//!
//! 只有 agent 保存结果，但宿主可以把结果目录放在工作目录里，而命令（包括容器里的命令）
//! 也会往工作目录写。所以经那里的链接通向的东西一概不读也不写：本身是链接的文件不读写，
//! 在工作目录下经过链接才到达的目录也不读写。

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use zx_core::hooks::{Hook, HookContext, HookResult, HookStage};
use zx_core::tools::{Effects, Tool, ToolContext, ToolOutput};

use crate::builtin::ai::{ToolCall, ToolDef};
use crate::builtin::tools::paging::{Links, Pager, read_text};
use crate::builtin::tools::{READ_CANCELLED, READ_OUTPUT, parse_args, unless_cancelled};

/// 保存的结果的最大大小，因此也是 [`OutputStoreConfig::max_file_bytes`] 的最大值。
pub const MAX_FILE_BYTES: usize = 1024 * 1024;
/// [`OutputStoreConfig::threshold_bytes`] 的最小值：一页（含页脚）不超过阈值，
/// 而光页脚就占大约一百字节。
pub const MIN_THRESHOLD_BYTES: usize = 256;
/// 默认的阈值，也是不保存任何结果时一页的大小。
pub const DEFAULT_PAGE_BYTES: usize = 8 * 1024;
/// 默认情况下保存一个结果最多可用的时间：低于钩子的默认超时，这样磁盘慢时结果留在原处，
/// 而不是因那个超时而丢失。
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(3);
/// 默认情况下保存的结果保留多久：一周，让几天后恢复的对话还能接着读结果，同时目录不再一直增长。
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(7 * SECONDS_PER_DAY);
/// [`OutputStoreConfig::max_age`] 的最小值：多个会话可能共用这个目录，
/// 更短的保留时间会删掉仍在工作的会话的结果。
pub const MIN_MAX_AGE: Duration = Duration::from_secs(SECONDS_PER_DAY);
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;
/// 存储创建输出目录时写入其中：保存的结果可能含有敏感数据，而这个目录可能位于受版本控制的工作树里。
const GITIGNORE: &str = "# Stored tool results may contain sensitive data.\n*\n";

/// 结果怎样保存：保存在哪里、从多大开始保存、最大多大。目录由宿主选择；用
/// [`OutputStoreConfig::new`] 与结构体更新语法构造设置。
#[derive(Clone, Debug)]
pub struct OutputStoreConfig {
    /// 结果保存的位置；相对路径相对于会话的工作目录（[`OutputStore::new`]）。
    pub directory: PathBuf,
    /// 大于这个大小的结果会被保存；`None` 不保存任何结果，但之前保存的结果仍可读取。
    pub threshold_bytes: Option<usize>,
    /// 文件大小的硬上限，最多 [`MAX_FILE_BYTES`]。写入与实际读取都受它约束。
    pub max_file_bytes: usize,
    /// 保存一个结果最多可用多长时间，超过就改为留在原处。保持它低于注册落盘钩子时用的超时（默认为
    /// [`DEFAULT_HOOK_TIMEOUT`](zx_core::hooks::DEFAULT_HOOK_TIMEOUT)）：那个超时先触发时，
    /// 工具的输出会被扣下。超时的写入之后仍可能完成，留下它的文件。
    pub write_timeout: Duration,
    /// 保存的结果按其文件的最后修改时间保留多久：每个会话的钩子在第一次保存结果之前，在
    /// `write_timeout` 内删除更旧的结果。`None` 一直保留；至少为 [`MIN_MAX_AGE`]。
    pub max_age: Option<Duration>,
}

impl OutputStoreConfig {
    /// 把结果保存到 `directory` 的设置：超过 [`DEFAULT_PAGE_BYTES`] 的结果才保存，每个最多
    /// [`MAX_FILE_BYTES`]，在 [`DEFAULT_WRITE_TIMEOUT`] 内写完，保留 [`DEFAULT_MAX_AGE`]。
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            threshold_bytes: Some(DEFAULT_PAGE_BYTES),
            max_file_bytes: MAX_FILE_BYTES,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            max_age: Some(DEFAULT_MAX_AGE),
        }
    }

    /// 检查设置：指定了目录；文件大小上限不超过 [`MAX_FILE_BYTES`]；有阈值时，阈值至少为
    /// [`MIN_THRESHOLD_BYTES`] 且不超过那个上限；有保留时间时，保留时间至少为 [`MIN_MAX_AGE`]。
    pub fn validate(&self) -> Result<(), InvalidOutputStoreConfig> {
        if self.directory.as_os_str().is_empty() {
            return Err(InvalidOutputStoreConfig::EmptyDirectory);
        }
        if self.max_file_bytes == 0 || self.max_file_bytes > MAX_FILE_BYTES {
            return Err(InvalidOutputStoreConfig::MaxFileBytes(self.max_file_bytes));
        }
        if let Some(threshold) = self.threshold_bytes
            && !(MIN_THRESHOLD_BYTES..=self.max_file_bytes).contains(&threshold)
        {
            return Err(InvalidOutputStoreConfig::ThresholdBytes {
                threshold,
                max_file_bytes: self.max_file_bytes,
            });
        }
        if let Some(max_age) = self.max_age
            && max_age < MIN_MAX_AGE
        {
            return Err(InvalidOutputStoreConfig::MaxAge(max_age));
        }
        Ok(())
    }
}

/// [`OutputStoreConfig`] 中无法使用的设置。`Display` 用结构体里的字段名称呼它；
/// 从自己的文件读取设置的宿主可以按变体匹配，报出自己的键名。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidOutputStoreConfig {
    /// `directory` 为空。
    #[error("directory is empty")]
    EmptyDirectory,
    /// `max_file_bytes`（即这里给出的值）为零或超过 [`MAX_FILE_BYTES`]。
    #[error("max_file_bytes is {0}; it must be 1..={max}", max = MAX_FILE_BYTES)]
    MaxFileBytes(usize),
    /// `threshold_bytes` 小于 [`MIN_THRESHOLD_BYTES`] 或大于 `max_file_bytes`。
    #[error(
        "threshold_bytes is {threshold}; it must be {min}..={max_file_bytes} (max_file_bytes), or None to store nothing",
        min = MIN_THRESHOLD_BYTES
    )]
    ThresholdBytes { threshold: usize, max_file_bytes: usize },
    /// `max_age`（即这里给出的值）短于 [`MIN_MAX_AGE`]。
    #[error(
        "max_age is {0:?}; it must be at least {min:?}, or None to keep the results",
        min = MIN_MAX_AGE
    )]
    MaxAge(Duration),
}

/// 从 `cwd` 到 `cwd.join(below)` 途经、位于 `cwd` 之下的路径，按 `below` 的写法给出。退回到 `cwd`
/// 的 `..` 会继续跟随，因为它之后的目录又在 `cwd` 之下；退到 `cwd` 之上的 `..` 就离开了 `cwd`，
/// 其后的路径都不在它之下。
fn on_the_way(cwd: &Path, below: &Path) -> Vec<PathBuf> {
    let (mut path, mut depth, mut paths) = (cwd.to_path_buf(), 0_usize, Vec::new());
    for part in below.components() {
        path.push(part);
        match part {
            Component::Normal(_) => {
                depth += 1;
                paths.push(path.clone());
            }
            Component::ParentDir if depth == 0 => break,
            Component::ParentDir => depth -= 1,
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    paths
}

/// 保存的结果在文件系统中的位置与设置。写入的钩子与读取的工具各有一份独立的副本；
/// 两者之间不共享打开的文件或内存中的目录。
#[derive(Clone)]
pub struct OutputStore {
    config: OutputStoreConfig,
    /// 通往结果目录途经的目录，按目录路径的写法给出，只取位于工作目录之下的部分，由外到内；
    /// 目录在工作目录之外时为空。命令会写工作目录，所以这些目录都不能是符号链接。
    below_cwd: Vec<PathBuf>,
}

impl OutputStore {
    /// 在 `cwd` 中工作的会话的存储，相对目录以 `cwd` 为基准解析；检查设置，不创建文件。错误：
    /// [`OutputStoreConfig::validate`] 拒绝的设置。
    pub fn new(cwd: &Path, mut config: OutputStoreConfig) -> Result<Self, InvalidOutputStoreConfig> {
        config.validate()?;
        config.directory = cwd.join(config.directory);
        let below_cwd = match config.directory.strip_prefix(cwd) {
            Ok(below) => on_the_way(cwd, below),
            Err(_) => Vec::new(),
        };
        Ok(Self { config, below_cwd })
    }

    /// 拒绝在工作目录之下经符号链接才到达的目录。能写那里的人（例如挂载了工作目录的容器里的命令）
    /// 可以在目录所在位置或其上级放一个指向别的目录的链接；那个目录既不读也不写。
    /// 位于工作目录或其上级的链接，或者通往配置在工作目录之外的目录途中的链接，属于用户自己。
    async fn check_directory(&self) -> Result<(), String> {
        for path in &self.below_cwd {
            match tokio::fs::symlink_metadata(path).await {
                Ok(found) if found.file_type().is_symlink() => {
                    return Err(format!(
                        "output directory {} is reached through the symbolic link {}; nothing is read or stored \
                         through it",
                        self.config.directory.display(),
                        path.display()
                    ));
                }
                Ok(_) => {}
                // 不存在，或者无法检查：从这里不会再有链接通向别处。不存在的会被创建为目录，
                // 其他问题由创建或打开时报出。
                Err(_) => return Ok(()),
            }
        }
        Ok(())
    }

    /// 创建目录及其忽略文件。
    async fn prepare_directory(&self) -> Result<(), String> {
        let directory = &self.config.directory;
        // 在创建之前检查：创建会穿过挡在途中的链接，在它指向的地方建出缺少的目录。
        self.check_directory().await?;
        let mut builder = tokio::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder
            .create(directory)
            .await
            .map_err(|error| format!("cannot create output directory {}: {error}", directory.display()))?;
        let ignore = directory.join(".gitignore");
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&ignore).await {
            Ok(mut file) => file
                .write_all(GITIGNORE.as_bytes())
                .await
                .map_err(|error| format!("cannot write {}: {error}", ignore.display())),
            // 保留已有的文件：用户可能编辑过它。
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(format!("cannot create {}: {error}", ignore.display())),
        }
    }

    /// 在可以使用的目录里（见模块文档），删除早于 [`OutputStoreConfig::max_age`] 的已保存结果。
    async fn remove_expired(&self) {
        let Some(max_age) = self.config.max_age else {
            return;
        };
        if self.check_directory().await.is_err() {
            // 不碰这个目录；保存时会报告原因。
            return;
        }
        let directory = self.config.directory.clone();
        // 整个目录用一个阻塞任务处理，目录里可能有很多结果；即使存储不再等它，它也会运行到底。
        let removal = tokio::task::spawn_blocking(move || remove_older_than(&directory, max_age, SystemTime::now()));
        // 删除过程 panic 或根本没运行时，文件留给下一个会话。
        let _ = removal.await;
    }

    /// 把 `text` 保存到一个新文件，返回它的输出 ID。
    async fn write(&self, text: &str) -> Result<String, String> {
        if text.len() > self.config.max_file_bytes {
            return Err(format!(
                "tool result is {} bytes, over the {} byte limit",
                text.len(),
                self.config.max_file_bytes
            ));
        }
        self.prepare_directory().await?;
        let id = uuid::Uuid::new_v4().to_string();
        let path = self.config.directory.join(format!("{id}.txt"));
        let mut options = tokio::fs::OpenOptions::new();
        // 只写新文件：路径上已有的东西一律不写，链接更是如此。
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .open(&path)
            .await
            .map_err(|error| format!("cannot create tool output {}: {error}", path.display()))?;
        let written = match file.write_all(text.as_bytes()).await {
            Ok(()) => file.flush().await,
            Err(error) => Err(error),
        };
        drop(file);
        if let Err(error) = written {
            // 尽力而为：写入已经失败，部分写入的文件也没有被引用。
            let _ = tokio::fs::remove_file(&path).await;
            return Err(format!("cannot write tool output {}: {error}", path.display()));
        }
        // 取消可能留下未被引用的部分文件。完整写入成功之前不返回 ID；UUID 文件名不会重用，
        // 也不会被覆盖。
        Ok(id)
    }

    fn path(&self, id: &str) -> Result<PathBuf, String> {
        let parsed = uuid::Uuid::parse_str(id)
            .map_err(|error| format!("invalid output ID: {error}; use the id from the footer of a tool result"))?;
        if parsed.to_string() != id {
            return Err("output ID must be a canonical UUID from the footer of a tool result".into());
        }
        Ok(self.config.directory.join(format!("{id}.txt")))
    }

    /// `path` 处保存的结果，读取时不跟随链接：能写这个目录的人可以在那里放一个链接，
    /// 它能指向这个进程可读的任何文件。
    async fn read(&self, path: &Path) -> Result<String, String> {
        self.check_directory().await?;
        // 超出 u64 的上限对文件能容纳的内容没有限制作用。
        let max = u64::try_from(self.config.max_file_bytes).unwrap_or(u64::MAX);
        read_text(path, max, Links::Refuse).await
    }

    /// 保存的结果 `id` 怎样翻页：一页连同页脚不超过阈值。
    fn pager<'a>(&self, id: &'a str) -> Pager<'a> {
        Pager {
            tool: READ_OUTPUT,
            argument: ("id", id),
            max_bytes: self.config.threshold_bytes.unwrap_or(DEFAULT_PAGE_BYTES),
        }
    }
}

/// 删除 `directory` 中按已保存结果命名、且按最后修改时间在 `now` 时已超过 `max_age` 的文件；
/// 返回删除的数量。链接既不跟随也不删除。
fn remove_older_than(directory: &Path, max_age: Duration, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else {
        // 不存在，或者无法列出：这里没有可删除的。
        return 0;
    };
    let mut removed = 0;
    // 读不出的条目不动。
    for entry in entries.flatten() {
        if !is_output_file_name(&entry.file_name()) {
            continue;
        }
        // 在 Unix 上取条目本身的元数据：不跟随链接。
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let expired = metadata.is_file()
            && metadata
                .modified()
                .ok()
                // 将来的时间不算有年龄。
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > max_age);
        // 删不掉的文件留着，由下一个会话再试。
        if expired && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// `name` 是否为已保存结果的文件名：规范形式的 UUID（即输出 ID）加 `.txt`。
fn is_output_file_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_suffix(".txt"))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id))
}

/// 把过长的工具结果保存为文件、在原处留下其第一页的钩子；这一页与 [`ReadOutputTool`] 返回的一样，
/// 带有说明如何接着读的页脚。
///
/// 自己给输出翻页的工具要豁免，以免把一页再保存一次。钩子链对它的 I/O 设有上限并负责取消；
/// 它何时运行、删除什么，见[模块文档](crate::builtin::output_store)。
pub struct SpillOutputs {
    store: OutputStore,
    exempt_tools: Vec<String>,
    /// 这个钩子是否已开始删除过期的结果：只做一次，在它保存第一个结果之前。
    swept: AtomicBool,
}

impl SpillOutputs {
    /// 保存到 `store` 的钩子，以及为它保存的内容翻页的 [`ReadOutputTool`]：宿主两者都要注册，
    /// 因为已保存结果的第一页会让模型用那个工具接着读。`exempt_tools` 是结果永不保存的工具。
    pub fn with_reader(store: OutputStore, exempt_tools: Vec<String>) -> (Self, ReadOutputTool) {
        let hook = Self {
            store: store.clone(),
            exempt_tools,
            swept: AtomicBool::new(false),
        };
        (hook, ReadOutputTool::new(store))
    }
}

#[async_trait]
impl Hook for SpillOutputs {
    fn stage(&self) -> HookStage {
        HookStage::Storage
    }

    async fn after_tool(&self, call: &ToolCall, mut output: ToolOutput, _ctx: &HookContext) -> HookResult<ToolOutput> {
        if !self.exempt_tools.contains(&call.name)
            && self
                .store
                .config
                .threshold_bytes
                .is_some_and(|threshold| output.content.len() > threshold)
        {
            let timeout = self.store.config.write_timeout;
            let storing = async {
                if !self.swept.swap(true, Ordering::Relaxed) {
                    self.store.remove_expired().await;
                }
                self.store.write(&output.content).await
            };
            let stored = match tokio::time::timeout(timeout, storing).await {
                Ok(stored) => stored,
                Err(_) => Err(format!("storing took longer than {timeout:?}")),
            };
            match stored {
                // 给出第一页，而不只是一个引用：模型不必再发请求就能看到结果的开头，
                // 只在需要其余部分时才接着读。
                Ok(id) => output.content = self.store.pager(&id).page(&output.content, 0)?,
                // 留在原处，如模块文档所述。
                Err(reason) => output
                    .content
                    .push_str(&format!("\n[not stored: {reason}; the result is shown inline]")),
            }
        }
        Ok(output)
    }
}

/// 只读取配置的输出目录中以 UUID 命名的普通文件，不跟随符号链接。偏移量按 UTF-8 字节计；
/// 放得下时每页都是整行，连同续读页脚不超过阈值。
pub struct ReadOutputTool {
    store: OutputStore,
}

impl ReadOutputTool {
    /// 读取之前保存在 `store` 中的内容的工具，不带负责保存的钩子；两者一起由
    /// [`SpillOutputs::with_reader`] 得到。恢复的会话之间保持相同的设置。
    pub fn new(store: OutputStore) -> Self {
        Self { store }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    id: String,
    #[serde(default)]
    offset: usize,
}

#[async_trait]
impl Tool for ReadOutputTool {
    fn name(&self) -> &str {
        READ_OUTPUT
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: READ_OUTPUT.into(),
            description: "Read on in a tool result that was too long to show whole. Such a result ends with a \
                          footer that names its id and the UTF-8 byte offset of the next page; pass both. Only \
                          results this agent stored are readable. Read-only."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The id in the footer of the tool result" },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "The offset in the footer; 0, the default, reads from the start"
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            }),
        }
    }

    fn effects(&self) -> Effects {
        Effects::ReadOnly
    }

    fn validate_arguments(&self, args: &Value) -> Result<(), String> {
        let args: Args = parse_args(args)?;
        self.store.path(&args.id).map(|_| ())
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
        let args: Args = parse_args(&args)?;
        let path = self.store.path(&args.id)?;
        let read = unless_cancelled(ctx, self.store.read(&path)).await;
        let text = read
            .ok_or(READ_CANCELLED)?
            .map_err(|error| format!("cannot read tool output: {error}"))?;
        Ok(ToolOutput::ok(self.store.pager(&args.id).page(&text, args.offset)?))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::builtin::test_support::make_fifo;

    #[tokio::test]
    async fn a_directory_named_through_dot_dot_is_checked_for_links_on_its_way() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("b")).unwrap();
        let store = OutputStore::new(dir.path(), OutputStoreConfig::new("a/../b/outputs")).unwrap();

        let error = store.check_directory().await.unwrap_err();

        assert!(error.contains("through the symbolic link"), "{error}");
    }

    #[test]
    fn only_expired_regular_files_named_like_an_output_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let named = |id: &str| dir.path().join(format!("{id}.txt"));
        let id = || uuid::Uuid::new_v4().to_string();
        let expired = named(&id());
        std::fs::write(&expired, "old").unwrap();
        let uppercase = named(&id().to_uppercase());
        std::fs::write(&uppercase, "not a canonical id").unwrap();
        std::fs::write(dir.path().join(".gitignore"), GITIGNORE).unwrap();
        let target = elsewhere.path().join("target.txt");
        std::fs::write(&target, "kept").unwrap();
        let link = named(&id());
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let directory = named(&id());
        std::fs::create_dir(&directory).unwrap();
        let fresh = named(&id());
        std::fs::write(&fresh, "fresh").unwrap();
        let later = SystemTime::now() + 2 * MIN_MAX_AGE;
        std::fs::File::options()
            .write(true)
            .open(&fresh)
            .unwrap()
            .set_modified(later)
            .unwrap();

        let removed = remove_older_than(dir.path(), MIN_MAX_AGE, later);

        assert_eq!(removed, 1);
        assert!(!expired.exists());
        for kept in [&uppercase, &dir.path().join(".gitignore"), &directory, &fresh, &target] {
            assert!(kept.exists(), "{}", kept.display());
        }
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        // 不存在的目录没有可删除的。
        assert_eq!(remove_older_than(&dir.path().join("missing"), MIN_MAX_AGE, later), 0);
    }

    #[test]
    fn only_the_directories_below_the_working_directory_are_on_the_way() {
        let cwd = Path::new("/w");
        let way = |below: &str| on_the_way(cwd, Path::new(below));
        assert_eq!(way("a/b"), [cwd.join("a"), cwd.join("a/b")]);
        assert_eq!(way("a/../b"), [cwd.join("a"), cwd.join("a/../b")]);
        assert_eq!(way("a/../../x"), [cwd.join("a")]);
        assert!(way("../x").is_empty());
    }

    #[tokio::test]
    async fn a_named_pipe_in_place_of_an_output_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let reader = ReadOutputTool::new(OutputStore::new(dir.path(), OutputStoreConfig::new("outputs")).unwrap());
        let outputs = dir.path().join("outputs");
        std::fs::create_dir_all(&outputs).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let path = outputs.join(format!("{id}.txt"));
        make_fifo(&path);
        let writer_path = path.clone();
        // 等待写入者的读取方会等到这个写入者，然后读到它写的内容，这样这种读取方会让测试失败，
        // 而不是让测试卡住。
        let writer = tokio::task::spawn_blocking(move || {
            let mut file = std::fs::OpenOptions::new().write(true).open(writer_path).unwrap();
            file.write_all(b"pipe contents")
        });
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let result = reader.execute(json!({"id": id}), &ctx).await;

        // 如果管道为读取打开的时间不够写入者使用，放开写入者。
        let _unblock = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        // 拒绝先关闭了管道时，出现 broken pipe 是预期的。
        let _ = writer.await.unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }
}
