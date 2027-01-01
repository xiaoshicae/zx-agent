//! 一个 JSONL 会话文件：一行头部，然后每行一条记录。
//!
//! 其中的函数会阻塞在文件系统上：存储在阻塞线程上运行它们（`JsonlStore::blocking`），
//! 记录则在独立的线程上写进文件（[`JsonlFile::append`]）。
//!
//! - `tests`，只在测试时编译：文件的锁、读取、修复结尾与追加

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use zx_core::transcript::{LoadedTranscript, TranscriptHeader, check_seq};

/// 从可能根本不是会话的文件中读取的头部行的最大长度。
const MAX_HEADER_BYTES: u64 = 1024 * 1024;

/// 作为会话文件第一行的头部：标记为 `session`，就像条目以其类型标记一样。
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HeaderLine {
    Session(TranscriptHeader),
}

/// `line` 中的头部，`line` 是 `path` 处会话文件中第一个非空白行；文件没有这样的行时为 `None`。
fn header_in(line: Option<&[u8]>, path: &Path) -> Result<TranscriptHeader> {
    let line = line.ok_or_else(|| anyhow!("session file {} is empty", path.display()))?;
    let HeaderLine::Session(header) =
        serde_json::from_slice(line).with_context(|| format!("{}: invalid session header", path.display()))?;
    Ok(header)
}

/// `line` 是否只含空白。
fn is_blank(line: &[u8]) -> bool {
    line.iter().all(u8::is_ascii_whitespace)
}

/// 读取 `path` 处会话文件失败时的说明。
fn cannot_read(path: &Path) -> String {
    format!("cannot read session file {}", path.display())
}

/// 以追加方式打开的会话文件。在 Unix 上它持有排他的 `flock(2)` 锁，直到被丢弃，所以在它能写入期间，
/// 第二个写入者无论在本进程还是其他进程都无法打开同一个文件。
pub(super) struct JsonlFile {
    path: PathBuf,
    file: File,
    /// 第一条记录之前要做的修复：打开不改动文件，此时会话的其他记录都已检查过。
    repair: Repair,
    /// 下一条记录必须具有的 `seq`。
    next_seq: u64,
}

/// 第一次追加之前文件需要做什么。
enum Repair {
    /// 文件以一条完整的记录及其换行符结尾。
    Nothing,
    /// 截掉不完整的最后一条记录，它从这个偏移处开始。
    Truncate(u64),
    /// 最后一条完整记录缺少换行符；补上。
    Terminate,
}

impl JsonlFile {
    /// 创建一个只含 `header` 的新文件。文件已存在时失败；头部写不进时也失败，不留下文件。
    /// 与 pi 不同，头部立即写入，所以即使运行在第一个回答之前就崩溃，也会留下记录。
    pub(super) fn create(path: &Path, header: &TranscriptHeader) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            zx_util::fs::create_private_dir(parent)
                .with_context(|| format!("cannot create the session directory {}", parent.display()))?;
        }
        let mut options = OpenOptions::new();
        options.append(true).create_new(true);
        // 会话中的工具输出可能含有密钥，所以只有所有者能读这个文件。
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options
            .open(path)
            .with_context(|| format!("cannot create session file {}", path.display()))?;
        Self::begin(file, path, header)
    }

    /// 在 `path` 处刚创建的 `file` 中开始会话：锁定它，写入 `header`。失败时删掉它：里面还没有会话，
    /// 留下的话，同一个路径以后就既建不了也打不开。
    fn begin(file: File, path: &Path, header: &TranscriptHeader) -> Result<Self> {
        let line = format!("{}\n", serde_json::to_string(&HeaderLine::Session(header.clone()))?);
        lock(&file, path)
            .and_then(|()| {
                (&file)
                    .write_all(line.as_bytes())
                    .with_context(|| format!("cannot write the header of {}", path.display()))
            })
            .inspect_err(|_| {
                // 删不掉时，要报告的仍是原来的错误。
                std::fs::remove_file(path).ok();
            })?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            repair: Repair::Nothing,
            next_seq: 1,
        })
    }

    /// 锁定已有的文件，读取它的头部与记录，不改动它。不完整的最后一行被忽略，
    /// 并在追加第一条记录之前修复（[`JsonlStore`](super::JsonlStore) 说明了它何时出现）。
    pub(super) fn open(path: &Path) -> Result<(LoadedTranscript, Self)> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
            .with_context(|| format!("cannot open session file {}", path.display()))?;
        // 在读取之前锁定：并发写入者未写完的行不能看成崩溃留下的。
        lock(&file, path)?;
        let mut content = Vec::new();
        file.read_to_end(&mut content).with_context(|| cannot_read(path))?;
        let loaded = parse(&content, path)?;
        let repair = match loaded.incomplete_tail_bytes {
            0 if !content.ends_with(b"\n") => Repair::Terminate,
            0 => Repair::Nothing,
            tail => Repair::Truncate(u64::try_from(content.len() - tail)?),
        };
        let opened = Self {
            path: path.to_path_buf(),
            file,
            repair,
            next_seq: u64::try_from(loaded.records.len())? + 1,
        };
        Ok((loaded, opened))
    }

    /// `seq` 不是下一条记录的编号时失败。
    pub(super) fn check_seq(&self, seq: u64) -> Result<()> {
        check_seq(seq, self.next_seq).with_context(|| format!("session file {}", self.path.display()))
    }

    /// 把 JSON 为 `json` 的下一条记录作为一行写进文件，写入后才交还文件。写入失败时关闭它：
    /// 可能留下了半行，下一条记录会粘在后面；再次打开会话时会修复它的结尾。
    ///
    /// 写入在独立的线程上进行：写入不再响应的卷会阻塞在内核里，
    /// 在那里它既不会卡住运行时与会话记录的追加超时，也不会阻止进程退出。这个 future 被丢弃时，
    /// 线程写完后关闭文件。
    pub(super) async fn append(mut self, json: &str) -> Result<Self> {
        // 这一行能挺过本进程的崩溃，但挺不过机器的崩溃：没有 fsync。
        let line = format!("{json}\n");
        let (written, result) = oneshot::channel();
        thread::Builder::new()
            .name("zx-session-writer".into())
            .spawn(move || {
                let result = self
                    .write(&line)
                    .with_context(|| format!("cannot write session file {}", self.path.display()));
                // 会话记录可能已经不再等待这次写入；那样就没有人需要它的结果。
                let _ = written.send(result.map(|()| self));
            })
            .context("cannot start the session writer thread")?;
        result
            .await
            .context("the session writer stopped before the write finished")?
    }

    /// 写入一条记录的 `line`；第一条之前截掉不完整的最后一条记录，或给缺少换行符的完整记录补上换行，
    /// 让它从新的一行开始。
    fn write(&mut self, line: &str) -> std::io::Result<()> {
        match std::mem::replace(&mut self.repair, Repair::Nothing) {
            Repair::Truncate(length) => self.file.set_len(length)?,
            Repair::Terminate => self.file.write_all(b"\n")?,
            Repair::Nothing => {}
        }
        self.file.write_all(line.as_bytes())?;
        self.next_seq += 1;
        Ok(())
    }
}

/// 读取会话文件，不锁定也不改动它。不完整的最后一行（例如写入者还没写完的记录）被忽略。
pub(super) fn read(path: &Path) -> Result<LoadedTranscript> {
    let content = std::fs::read(path).with_context(|| cannot_read(path))?;
    parse(&content, path)
}

/// 只读取会话文件的头部，不锁定也不改动它。跳过头部之前的空白行，与 [`parse`] 一样。
pub(super) fn read_header(path: &Path) -> Result<TranscriptHeader> {
    let file = File::open(path).with_context(|| cannot_read(path))?;
    let mut lines = BufReader::new(file).take(MAX_HEADER_BYTES);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = lines.read_until(b'\n', &mut line).with_context(|| cannot_read(path))?;
        if read == 0 || !is_blank(&line) {
            break;
        }
    }
    header_in((!is_blank(&line)).then_some(&line[..]), path)
}

/// `content` 的头部与完整记录，以及不完整的最后一行的长度。
fn parse(content: &[u8], path: &Path) -> Result<LoadedTranscript> {
    // 最后一次写入不完整时可能结束在一个 UTF-8 字符中间，所以逐条检查记录，而不是在 UTF-8
    // 解码时拒绝整个文件。
    let mut lines = content
        .split_inclusive(|&byte| byte == b'\n')
        .filter(|line| !is_blank(line));
    let header = header_in(lines.next(), path)?;
    let mut records = Vec::new();
    let mut incomplete_tail_bytes = 0;
    for (position, raw) in (1usize..).zip(lines) {
        // 只有文件的最后一行可能缺少换行符。
        if incomplete_tail(raw) {
            incomplete_tail_bytes = raw.len();
            break;
        }
        let record = std::str::from_utf8(raw).with_context(|| format!("{}: record {position}", path.display()))?;
        records.push(record.trim_end().to_string());
    }
    Ok(LoadedTranscript {
        header,
        records,
        incomplete_tail_bytes,
    })
}

/// 另一个描述符持有锁时，打开会持续尝试多久才报告文件正在使用。
/// 本进程正在启动的程序在运行之前持有本进程描述符的副本，
/// 所以刚被丢弃的会话记录可能还会持有锁一小会儿：在 macOS 上实测不到一毫秒，机器繁忙时更久。
#[cfg(unix)]
const LOCK_WAIT: Duration = Duration::from_millis(500);

/// 两次尝试之间最长的间隔；第一次间隔 1 ms，之后每次加倍。
#[cfg(unix)]
const LOCK_RETRY_MAX: Duration = Duration::from_millis(50);

/// 对整个文件加排他锁。锁一直持续到文件关闭，包括进程退出或被杀死时。锁被别处持有时，最多重试
/// [`LOCK_WAIT`]。
#[cfg(unix)]
fn lock(file: &File, path: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;

    let started = Instant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        // SAFETY: flock(2) 没有内存安全方面的前提条件；`file` 被借用，
        // 所以描述符在调用期间保持打开。
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        match error.kind() {
            // 调用被信号中断：立即重试。
            std::io::ErrorKind::Interrupted => {}
            std::io::ErrorKind::WouldBlock if started.elapsed() < LOCK_WAIT => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(LOCK_RETRY_MAX);
            }
            std::io::ErrorKind::WouldBlock => bail!(
                "session file {} is in use: another process or session has it open for writing",
                path.display()
            ),
            _ => return Err(error).with_context(|| format!("cannot lock session file {}", path.display())),
        }
    }
}

/// 没有 `flock(2)` 时，无法发现两个写入者。
#[cfg(not(unix))]
fn lock(_file: &File, _path: &Path) -> Result<()> {
    Ok(())
}

/// 最后一行 `raw` 是否是被崩溃截短的记录：缺少换行符，且是有效但未写完的 JSON 文本。
/// 完整的记录即使不是已知的条目，也从不当作不完整，因此会被报告，而不是悄悄删除。
fn incomplete_tail(raw: &[u8]) -> bool {
    if raw.ends_with(b"\n") {
        return false;
    }
    match serde_json::from_slice::<IgnoredAny>(raw) {
        Ok(_) => false,
        Err(error) if error.is_eof() => true,
        // 只有有效且未写完的 JSON 前缀才可以修复。不完整的 UTF-8
        // 结尾不能掩盖记录前面无关的语法错误。
        Err(_) => match std::str::from_utf8(raw) {
            Err(utf8) if utf8.error_len().is_none() => {
                serde_json::from_slice::<IgnoredAny>(&raw[..utf8.valid_up_to()]).is_err_and(|error| error.is_eof())
            }
            Ok(_) | Err(_) => false,
        },
    }
}

#[cfg(test)]
mod tests;
