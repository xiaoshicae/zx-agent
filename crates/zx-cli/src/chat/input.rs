//! 在整个进程生命周期内唯一的输入所有者，按 Tokio 的 stdin 文档的建议。

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};

use anyhow::{Context, Result};
use tokio::sync::mpsc;

use super::InputMode;

/// 同时限制预读量与单行输入的大小（含行尾符）。一起粘贴的多行合并到同样的大小为止；
/// 剩下的作为下一条消息的开头。
const MAX_LINE_BYTES: usize = 1024 * 1024;
const INPUT_QUEUE: usize = 8;

/// 输入所有者发出的一条消息。
pub(super) enum Line {
    /// 一个不含行尾符的完整行，或一起到达的若干行。
    Text(String),
    /// 完整读出但没有交付的一行，附原因。
    Rejected(String),
}

pub(super) type Lines = mpsc::Receiver<io::Result<Line>>;

pub(super) fn spawn(mode: InputMode) -> Result<Lines> {
    // 使用独立的句柄：只有这个线程读 stdin，而全局锁的缓冲区会掩盖是否还有输入在等待。
    let stdin = stdin_handle().context("cannot open terminal input")?;
    let (sender, receiver) = mpsc::channel(INPUT_QUEUE);
    let thread = std::thread::Builder::new()
        .name("zx-chat-input".into())
        .spawn(move || {
            let mut reader = Reader {
                inner: BufReader::new(stdin),
                carried: None,
            };
            loop {
                let line = match read_message(&mut reader, mode) {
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

fn stdin_handle() -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(File::from(io::stdin().as_fd().try_clone_to_owned()?))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(File::from(io::stdin().as_handle().try_clone_to_owned()?))
    }
}

struct Reader {
    inner: BufReader<File>,
    /// 合并粘贴内容时读到、但放不进这条消息的一行；它作为下一条消息的开头。
    carried: Option<String>,
}

/// 下一条消息；EOF 时为 `None`。在终端里，一行读完时已在等待的行是一起粘贴的，合成一条消息，
/// 除非第一行是斜杠命令。
fn read_message(reader: &mut Reader, mode: InputMode) -> io::Result<Option<String>> {
    let first = match reader.carried.take() {
        Some(line) => Some(line),
        None => read_line(&mut reader.inner)?,
    };
    let Some(mut text) = first else {
        return Ok(None);
    };
    if mode == InputMode::Terminal && !text.trim_start().starts_with('/') {
        while input_waiting(&mut reader.inner) {
            let Some(next) = read_line(&mut reader.inner)? else {
                break;
            };
            if text.len() + 1 + next.len() > MAX_LINE_BYTES {
                reader.carried = Some(next);
                break;
            }
            text.push('\n');
            text.push_str(&next);
        }
    }
    Ok(Some(text))
}

/// 能否不阻塞地再读一行。终端在通常模式下按整行交付，所以只有一起到达的行（如粘贴的内容）才会为
/// true。
#[cfg(unix)]
fn input_waiting(reader: &mut BufReader<File>) -> bool {
    use std::os::fd::AsRawFd;

    if !reader.buffer().is_empty() {
        return true;
    }
    let mut poll = libc::pollfd {
        fd: reader.get_ref().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll` 读取一个已初始化、存活时间长于这次调用的 pollfd；超时为零时立即返回。
    // 描述符保持打开，归 `reader` 所有。
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0 && poll.revents & libc::POLLIN != 0
}

#[cfg(not(unix))]
fn input_waiting(_reader: &mut BufReader<File>) -> bool {
    false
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

    #[cfg(unix)]
    mod pasted {
        use std::io::Write;
        use std::os::fd::OwnedFd;

        use super::*;

        fn pipe() -> (Reader, io::PipeWriter) {
            let (reader, writer) = io::pipe().unwrap();
            let reader = Reader {
                inner: BufReader::new(File::from(OwnedFd::from(reader))),
                carried: None,
            };
            (reader, writer)
        }

        #[test]
        fn lines_that_arrived_together_form_one_message_in_a_terminal() {
            let (mut reader, mut writer) = pipe();
            writer.write_all("第一行\n第二行\nthird\n".as_bytes()).unwrap();
            assert_eq!(
                read_message(&mut reader, InputMode::Terminal).unwrap().as_deref(),
                Some("第一行\n第二行\nthird")
            );
            writer.write_all(b"later\n").unwrap();
            assert_eq!(
                read_message(&mut reader, InputMode::Terminal).unwrap().as_deref(),
                Some("later")
            );
            drop(writer);
            assert!(read_message(&mut reader, InputMode::Terminal).unwrap().is_none());
        }

        #[test]
        fn a_script_consumes_one_line_per_message() {
            let (mut reader, mut writer) = pipe();
            writer.write_all(b"one\ntwo\n").unwrap();
            assert_eq!(
                read_message(&mut reader, InputMode::Script).unwrap().as_deref(),
                Some("one")
            );
            assert_eq!(
                read_message(&mut reader, InputMode::Script).unwrap().as_deref(),
                Some("two")
            );
        }

        #[test]
        fn a_joined_message_stays_within_the_line_limit() {
            let (mut reader, mut writer) = pipe();
            let big = "x".repeat(MAX_LINE_BYTES / 2 + 1);
            let thread = std::thread::spawn(move || {
                writer.write_all(format!("{big}\n{big}\nrest\n").as_bytes()).unwrap();
            });
            let first = read_message(&mut reader, InputMode::Terminal).unwrap().unwrap();
            assert_eq!(first.len(), MAX_LINE_BYTES / 2 + 1);
            let second = read_message(&mut reader, InputMode::Terminal).unwrap().unwrap();
            assert_eq!(
                second.len(),
                MAX_LINE_BYTES / 2 + 1 + 5,
                "the carried line heads the next message"
            );
            assert!(second.ends_with("\nrest"));
            thread.join().unwrap();
        }

        #[test]
        fn a_slash_command_is_never_joined_with_the_next_line() {
            let (mut reader, mut writer) = pipe();
            writer.write_all(b"/model next\nsecond\n").unwrap();
            assert_eq!(
                read_message(&mut reader, InputMode::Terminal).unwrap().as_deref(),
                Some("/model next")
            );
            assert_eq!(
                read_message(&mut reader, InputMode::Terminal).unwrap().as_deref(),
                Some("second")
            );
        }
    }
}
