//! chat 的文本模式在终端上绘制的内容：颜色，以及光标位置，让每一行都从新的一行开始。
//!
//! 回答写到 stdout，其他内容写到 stderr。两者通常共用一个终端，所以用一份记录同时跟踪；两者分开时，
//! 最坏情况是多出一个空行。

use std::io::Write;
use std::time::Duration;

/// 开启颜色时一行如何着色。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    /// 模型的回答，以及用户必须原样阅读的内容。
    Plain,
    /// 进度与事务性信息。
    Dim,
    /// 需要仔细阅读的内容，例如等待审批的调用。
    Strong,
    /// 成功的调用，或补丁增加的行。
    Ok,
    /// 审批与可恢复的问题。
    Warn,
    /// 失败，或补丁删除的行。
    Error,
    /// 输入提示符。
    Prompt,
}

#[derive(Clone, Copy)]
pub(super) struct Style {
    color: bool,
}

impl Style {
    pub(super) fn new(color: bool) -> Self {
        Self { color }
    }

    /// 只对不是 `dumb` 的交互式终端输出颜色；`NO_COLOR`
    /// 设为非空值时一律不输出（<https://no-color.org>）。
    pub(super) fn auto(stderr_is_terminal: bool) -> Self {
        let color = stderr_is_terminal
            && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
            && std::env::var_os("TERM").is_none_or(|value| value != "dumb");
        Self { color }
    }

    pub(super) fn paint(&self, tone: Tone, text: &str) -> String {
        let code = match tone {
            Tone::Plain => return text.to_string(),
            Tone::Dim => "2",
            Tone::Strong | Tone::Prompt => "1",
            Tone::Ok => "32",
            // 同时加粗：普通的黄色在浅色背景上很淡。
            Tone::Warn => "1;33",
            Tone::Error => "31",
        };
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

pub(super) struct Terminal {
    style: Style,
    /// 只在交互式 stdout 上在回答前后留空行。
    spaced: bool,
    /// 最后一次写入留下未完成行的那个流。
    open_line: Option<Stream>,
    last_line_blank: bool,
    /// 正在流式输出回答的文本。
    in_answer: bool,
}

impl Terminal {
    pub(super) fn new(style: Style, spaced: bool) -> Self {
        Self {
            style,
            spaced,
            open_line: None,
            last_line_blank: false,
            in_answer: false,
        }
    }

    pub(super) fn style(&self) -> Style {
        self.style
    }

    /// 回答的一段，写到 stdout。[`Self::end_answer`] 之后的第一段从新的一行开始；
    /// 在交互式终端上前面先留一个空行。
    pub(super) fn answer_text(&mut self, text: &str) {
        if !self.in_answer {
            self.in_answer = true;
            self.ensure_line_start();
            if self.spaced {
                self.ensure_blank_line(Stream::Stdout);
            }
        }
        self.write(Stream::Stdout, text);
    }

    /// 回答已完成：结束它所在的行，在交互式终端上再留一个空行。
    pub(super) fn end_answer(&mut self) {
        if !self.in_answer {
            return;
        }
        self.in_answer = false;
        self.ensure_line_start();
        if self.spaced {
            self.ensure_blank_line(Stream::Stdout);
        }
    }

    /// stderr 上单独占一行的一行文字。
    pub(super) fn line(&mut self, tone: Tone, text: &str) {
        self.ensure_line_start();
        let painted = self.style.paint(tone, text);
        self.write(Stream::Stderr, &format!("{painted}\n"));
    }

    /// stderr 上的输入提示符，不带行尾符。
    pub(super) fn prompt(&mut self, text: &str) {
        self.ensure_line_start();
        let painted = self.style.paint(Tone::Prompt, text);
        self.write(Stream::Stderr, &painted);
    }

    /// 显示在输入提示符之后的文本，就像用户输入的一样，并结束这一行。
    pub(super) fn echo(&mut self, text: &str) {
        self.write(Stream::Stderr, &format!("{text}\n"));
    }

    /// 终端回显了用户输入的一行，所以光标位于新一行的开头，在已绘制的内容下方。
    pub(super) fn input_echoed(&mut self) {
        self.open_line = None;
        self.last_line_blank = false;
    }

    /// 结束未完成的行，例如在进程退出前。
    pub(super) fn finish(&mut self) {
        self.ensure_line_start();
    }

    /// 在留下未完成行的那个流上结束该行，让经管道输出的 stdout 始终以换行结尾。
    fn ensure_line_start(&mut self) {
        if let Some(stream) = self.open_line {
            self.write(stream, "\n");
        }
    }

    fn ensure_blank_line(&mut self, stream: Stream) {
        if !self.last_line_blank {
            self.write(stream, "\n");
        }
    }

    fn write(&mut self, stream: Stream, text: &str) {
        if text.is_empty() {
            return;
        }
        let was_at_line_start = self.open_line.is_none();
        // stdout 或 stderr 关闭后就没有人可以显示更多内容了；提示仍然返回报告。
        let _ = match stream {
            Stream::Stdout => {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(text.as_bytes()).and_then(|()| stdout.flush())
            }
            Stream::Stderr => {
                let mut stderr = std::io::stderr().lock();
                stderr.write_all(text.as_bytes()).and_then(|()| stderr.flush())
            }
        };
        self.open_line = if text.ends_with('\n') { None } else { Some(stream) };
        self.last_line_blank = text.ends_with("\n\n") || (text == "\n" && was_at_line_start);
    }
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

/// 十秒以内显示为 `1.2s`，以上显示整秒。
pub(super) fn elapsed_text(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.1}s")
    } else {
        format!("{secs:.0}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_wrap_text_only_when_enabled() {
        let on = Style { color: true };
        let off = Style { color: false };
        assert_eq!(on.paint(Tone::Warn, "x"), "\x1b[1;33mx\x1b[0m");
        assert_eq!(on.paint(Tone::Ok, "x"), "\x1b[32mx\x1b[0m");
        assert_eq!(on.paint(Tone::Plain, "x"), "x");
        assert_eq!(off.paint(Tone::Warn, "x"), "x");
    }

    #[test]
    fn elapsed_shows_tenths_only_under_ten_seconds() {
        assert_eq!(elapsed_text(Duration::from_millis(1234)), "1.2s");
        assert_eq!(elapsed_text(Duration::from_millis(12_345)), "12s");
    }
}
