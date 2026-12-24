//! chat 的输入一侧：终端或管道的行，以及停止信号。
//!
//! stdin 在整个进程生命周期内只有一个读者，按 Tokio 的 stdin 文档的建议，是一个专用的线程。

use std::io::{self, BufRead, IsTerminal, Read};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use zx_app::shutdown::Signals;

use super::output::Output;
use super::term::Tone;

/// 同时限制预读量与单行输入的大小（含行尾符）。
const MAX_LINE_BYTES: usize = 1024 * 1024;
const INPUT_QUEUE: usize = 8;

/// 行从哪里来。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputMode {
    /// 用户在终端里输入：显示提示符，任务运行期间的行是插话。
    Terminal,
    /// 管道或文件：每一行等前一行的任务结束。
    Script,
}

/// 逐行的输入与停止信号，由空闲时的 REPL 与进行中的运行轮流等待。
pub(super) struct TerminalInput {
    pub(super) lines: mpsc::Receiver<io::Result<Line>>,
    pub(super) signals: Signals,
    pub(super) mode: InputMode,
}

/// 读者线程发出的一行。
pub(super) enum Line {
    /// 一个不含行尾符的完整行。
    Text(String),
    /// 完整读出但没有交付的一行，附原因。
    Rejected(String),
}

/// 收到的一行；输入结束后为 `None`。
pub(super) type Received = Option<io::Result<Line>>;

impl TerminalInput {
    /// 开始读 stdin 并接管停止信号。
    pub(super) fn open() -> Result<Self> {
        let mode = if io::stdin().is_terminal() {
            InputMode::Terminal
        } else {
            InputMode::Script
        };
        Ok(Self {
            signals: Signals::new().context("cannot register chat signal handlers")?,
            lines: spawn()?,
            mode,
        })
    }

    /// `line` 的文本；没有交付的一行在说明原因后为 `None`：它既不结束对话，也不结束当前任务。
    pub(super) fn text(&self, line: io::Result<Line>, output: &mut Output) -> Result<Option<String>> {
        if self.mode == InputMode::Terminal {
            output.terminal.input_echoed();
        }
        match line.context("cannot read terminal input")? {
            Line::Text(text) => Ok(Some(text)),
            Line::Rejected(reason) => {
                output.line(Tone::Warn, &format!("[chat] input rejected: {reason}"));
                Ok(None)
            }
        }
    }
}

/// 读 stdin 的线程发出的行。输入结束或读取失败后不再有行。
fn spawn() -> Result<mpsc::Receiver<io::Result<Line>>> {
    let (sender, receiver) = mpsc::channel(INPUT_QUEUE);
    let thread = std::thread::Builder::new()
        .name("zx-chat-input".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                let line = match read_line(&mut stdin) {
                    Ok(Some(text)) => Ok(Line::Text(text)),
                    Ok(None) => break,
                    // 过长或非 UTF-8 的行已被整行读掉；之后的行完好。
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(Line::Rejected(error.to_string())),
                    Err(error) => Err(error),
                };
                let failed = line.is_err();
                if sender.blocking_send(line).is_err() {
                    // chat 已退出，不再需要输入。
                    break;
                }
                if failed {
                    break;
                }
            }
        })
        .context("cannot start terminal input reader")?;
    // 终端读取无法取消。这个专用的操作系统线程一直存活到 EOF 或进程退出；它不是 Tokio 的阻塞任务，
    // 不会拖住运行时的关闭。
    drop(thread);
    Ok(receiver)
}

/// 不含行尾符的下一行；EOF 时为 `None`。过长与非 UTF-8 的行被整行读掉，报告为 `InvalidData`，
/// 这样下一行从头开始、完好无损。
fn read_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    let limit = u64::try_from(MAX_LINE_BYTES).expect("one MiB fits in u64") + 1;
    let read = reader.by_ref().take(limit).read_until(b'\n', &mut bytes)?;
    if read == 0 {
        return Ok(None);
    }
    if bytes.len() > MAX_LINE_BYTES {
        // 跳过这一行的剩余部分，不缓冲。
        if bytes.last() != Some(&b'\n') {
            reader.skip_until(b'\n')?;
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("input line exceeds {MAX_LINE_BYTES} bytes and was discarded"),
        ));
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_unicode_crlf_empty_lines_and_a_final_line_without_newline() {
        let mut input = io::Cursor::new("你好\r\n\n尾行".as_bytes());
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("你好"));
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some(""));
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("尾行"));
        assert!(read_line(&mut input).unwrap().is_none());
    }

    #[test]
    fn accepts_the_exact_byte_limit() {
        let data = vec![b'x'; MAX_LINE_BYTES];
        assert_eq!(
            read_line(&mut io::Cursor::new(data)).unwrap().unwrap().len(),
            MAX_LINE_BYTES
        );
    }

    #[test]
    fn rejects_oversized_input_instead_of_sending_a_truncated_character() {
        let data = format!("{}界\n", "x".repeat(MAX_LINE_BYTES - 1));
        let error = read_line(&mut io::Cursor::new(data)).unwrap_err();
        assert!(error.to_string().contains("exceeds"));
    }

    #[test]
    fn an_oversized_line_is_discarded_whole_so_the_next_line_is_intact() {
        let data = format!("{}\nnext\n", "x".repeat(MAX_LINE_BYTES + 5));
        let mut input = io::Cursor::new(data.into_bytes());
        assert!(read_line(&mut input).unwrap_err().to_string().contains("exceeds"));
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("next"));
    }

    #[test]
    fn invalid_utf8_is_an_input_error() {
        assert_eq!(
            read_line(&mut io::Cursor::new([0xff, b'\n'])).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
