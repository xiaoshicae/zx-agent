//! `grep`、`find` 与 `ls` 工具：不需要 bash 命令的只读搜索（pi:
//! coding-agent/src/core/tools/grep.ts、find.ts 与 ls.ts）。
//!
//! 它们通过执行环境运行系统程序，所以在容器中搜索的是容器。装有 ripgrep 时使用它，此时会遵守
//! `.gitignore`；pi 会下载 ripgrep，zx-agent 不这样做。没有 ripgrep 时由系统的 `grep` 与 `find`
//! 完成工作，只跳过版本控制目录。模型给出的每个值都以单引号括起交给 shell，所以从不会被解释。
//!
//! 本模块存放这些工具共用的部分：运行脚本并读取其输出、限制并报告结果，以及脚本的各个片段。
//! 每个工具各在自己的模块里。

mod find;
mod grep;
mod ls;

use std::time::Duration;

use serde_json::json;
use zx_core::tools::{ToolContext, ToolOutput};
use zx_util::text::{prefix_noted, prefix_within};

pub use self::find::FindTool;
pub use self::grep::GrepTool;
pub use self::ls::LsTool;
use super::path_text;
use super::truncate::{MAX_BYTES, MAX_LINES, head_within, truncate_head_noted};
use crate::builtin::executor::{CAPTURE_MAX_BYTES, CommandEnd, Executor, ShellCommand};

/// 一次搜索最长的等待时间：耗时更长的搜索与其等待，不如缩小范围，错误信息也会这样说。
const TIMEOUT: Duration = Duration::from_secs(60);
/// 显示的最长行，按字节计；更长的匹配行会被截短（pi: `GREP_MAX_LINE_LENGTH`）。
const MAX_LINE_BYTES: usize = 500;
/// 脚本写到标准错误、说明由哪个程序执行搜索的标记。
const ENGINE_MARKER: &str = "zx-engine=";
/// 引擎标记给 ripgrep 的名字；其他任何名字都是代替它执行搜索的系统程序。
const RIPGREP: &str = "rg";
/// 版本控制系统的目录，在无法读取 `.gitignore` 时跳过。
const VCS_DIRECTORIES: [&str; 3] = [".git", ".hg", ".svn"];
/// 被截短到 [`MAX_LINE_BYTES`] 的行之后的说明。
const LINE_TRUNCATED: &str = " [line truncated]";
/// 一个 glob 的花括号最多展开成多少个 glob：它们都写进同一条命令，而命令的长度有限。
const MAX_ALTERNATIVES: usize = 256;

/// 把 `text` 写成一个用单引号括起的 shell 词：其中的内容都不会被解释。
pub(super) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// 过滤器：比 `shown` 多保留一行，以便发现结果超出上限；并把每行截到比显示长度多一个字节，
/// 以便也能发现截断。[`MAX_LINES`] 行这样长度的行不会超过执行环境为命令输出保留的量
/// （执行环境保留的是末尾），所以搜索要显示的开头部分永远不会被丢掉。`cut` 在 C locale 下按字节计数：
/// 若按字符计数，它会在第一个不是用户编码文本的行处停下，其后的每一行都会丢失。
fn first_lines(shown: usize) -> String {
    format!("head -n {} | LC_ALL=C cut -c 1-{}", shown + 1, MAX_LINE_BYTES + 1)
}

// 显示最多行数的搜索经 `first_lines` 保留下来的内容（每行连同换行符）不超过执行环境保留的量。
const _: () = assert!((MAX_LINES + 1) * (MAX_LINE_BYTES + 2) <= CAPTURE_MAX_BYTES);

/// 去掉每个路径前 `./` 的过滤器：ripgrep 与 grep 打印 `.`（它们默认搜索的目录）下的路径时会带上它。
/// `sed` 在 C locale 下按字节读取：若按字符读取，macOS 的 `sed` 会在不是用户编码文本的行处停下，
/// 什么也不输出。
const WITHOUT_DOT_SLASH: &str = "LC_ALL=C sed 's|^\\./||'";

/// 搜索脚本：装有 ripgrep 时用 `rg` 搜索，否则用名为 `name` 的程序 `fallback`；
/// 两者都在标准错误上用引擎标记表明自己的身份。
fn choose_engine(rg: &str, name: &str, fallback: &str) -> String {
    format!(
        "if command -v rg >/dev/null 2>&1; then echo {ENGINE_MARKER}{RIPGREP} >&2; {rg}; \
         else echo {ENGINE_MARKER}{name} >&2; {fallback}; fi"
    )
}

/// ripgrep 对版本控制目录的排除。它放在模型给出的 glob 之后：在 ripgrep 中，后面的 glob
/// 覆盖前面的。
fn ripgrep_excludes() -> String {
    VCS_DIRECTORIES
        .iter()
        .map(|directory| format!("--glob '!{directory}'"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 一个搜索脚本的输出：输出的行、由哪个程序搜索，以及错误。
struct Searched {
    stdout: String,
    /// 去掉引擎标记后的标准错误。
    stderr: String,
    /// 脚本选中的程序名，取自它的标记：[`RIPGREP`] 或系统程序。
    engine: Option<String>,
}

impl Searched {
    /// 是否由 ripgrep 搜索。
    fn by_ripgrep(&self) -> bool {
        self.engine.as_deref() == Some(RIPGREP)
    }

    /// 系统程序代替 ripgrep 搜索时的说明：由谁搜索，以及除 `.gitignore` 外还有什么（`also`）没有应用。
    fn engine_note(&self, also: Option<&str>) -> Option<String> {
        let program = self.engine.as_deref().filter(|name| *name != RIPGREP)?;
        let not_applied = match also {
            Some(also) => format!(".gitignore and {also} were"),
            None => ".gitignore was".to_string(),
        };
        Some(format!(
            "ripgrep is not installed, so {program} searched and {not_applied} not applied"
        ))
    }

    /// 搜索的结果：`text`，之后每条说明各占一行；细节里写明由哪个程序搜索。
    fn output(&self, mut text: String, notes: &[String]) -> ToolOutput {
        for note in notes {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("[{note}]\n"));
        }
        let output = ToolOutput::ok(text);
        match &self.engine {
            Some(engine) => output.with_details(json!({ "engine": engine })),
            None => output,
        }
    }
}

/// 用 `executor` 在调用的工作目录中运行 `script`。
async fn search(executor: &dyn Executor, script: &str, ctx: &ToolContext) -> Result<Searched, String> {
    let command = ShellCommand {
        command: script,
        cwd: &ctx.cwd,
        timeout: TIMEOUT,
    };
    let output = executor.run(&command, &ctx.cancel).await?;
    match output.end {
        CommandEnd::Exited(_) => {}
        CommandEnd::TimedOut => {
            return Err(format!(
                "the search took longer than {TIMEOUT:?} and was stopped; narrow the path or the pattern"
            ));
        }
        CommandEnd::Cancelled => return Err("the search was cancelled".into()),
        CommandEnd::Signaled => return Err("the search was ended by a signal".into()),
        CommandEnd::WaitFailed(error) => return Err(format!("cannot wait for the search: {error}")),
    }
    let mut engine = None;
    // 与 stdout 一样有损解码：一个零散的字节不能让引擎标记或错误被藏起来。
    let stderr_text = String::from_utf8_lossy(&output.stderr.bytes);
    let mut stderr = Vec::new();
    for line in stderr_text.lines() {
        match line.strip_prefix(ENGINE_MARKER) {
            Some(name) => engine = Some(name.to_string()),
            None => stderr.push(line),
        }
    }
    Ok(Searched {
        stdout: String::from_utf8_lossy(&output.stdout.bytes).into_owned(),
        stderr: stderr.join("\n"),
        engine,
    })
}

/// 每行在字符边界处截到 [`MAX_LINE_BYTES`]，然后整段文本像其他工具输出一样限长。返回文本，
/// 以及是否有内容被截掉。
fn bound(text: &str) -> (String, bool) {
    let mut cut = false;
    let mut lines = String::with_capacity(text.len().min(MAX_BYTES * 2));
    for line in text.lines() {
        if line.len() > MAX_LINE_BYTES {
            lines.push_str(prefix_within(line, MAX_LINE_BYTES));
            lines.push_str(LINE_TRUNCATED);
            cut = true;
        } else {
            lines.push_str(line);
        }
        lines.push('\n');
    }
    let kept = head_within(&lines, MAX_LINES, MAX_BYTES);
    (kept.to_string(), cut || kept.len() < lines.len())
}

/// 搜索对其结果的说明：什么也没找到时、找到的行没有全部显示时，以及有行被截短时。
#[derive(Clone, Copy)]
struct Wording {
    empty: &'static str,
    /// 找到的比显示的多，例如 "more files match"。
    more: &'static str,
    /// 要看到其余部分该怎么做。
    advice: &'static str,
    /// 太长、无法完整显示的行已被截短，例如 "long paths were truncated"。
    long_lines: &'static str,
    /// 系统程序代替 ripgrep 搜索时，除 `.gitignore` 外还漏掉了什么。
    also_not_applied: Option<&'static str>,
}

/// 最多显示 `shown` 行的搜索的结果：先是这些行，然后是 `wording` 给出的说明，再是由哪个程序搜索、
/// 它漏掉了什么、报告了什么。只要有行没显示出来，无论是因为 `shown` 还是因为结果的上限，
/// 都有一条说明写明显示了多少行。只输出了错误的搜索以这些错误失败，错误像结果一样限长。
fn finish(searched: &Searched, shown: usize, wording: Wording) -> Result<ToolOutput, String> {
    let engine_note = searched.engine_note(wording.also_not_applied);
    if searched.stdout.trim().is_empty() {
        return match searched.stderr.trim() {
            // 系统程序的模式语法不同，“没有”也可能是它没认出模式，所以同样说明由谁搜索。
            "" => Ok(searched.output(wording.empty.to_string(), engine_note.as_slice())),
            errors => Err(truncate_head_noted(errors, "errors")),
        };
    }
    let mut all: Vec<&str> = searched.stdout.lines().collect();
    let more = all.len() > shown;
    all.truncate(shown);
    let (text, cut) = bound(&all.join("\n"));
    let kept = text.lines().count();
    let mut notes = Vec::new();
    if more || kept < all.len() {
        notes.push(format!(
            "{}; showing the first {kept} lines; {}",
            wording.more, wording.advice
        ));
    } else if cut {
        notes.push(wording.long_lines.to_string());
    }
    notes.extend(engine_note);
    if !searched.stderr.trim().is_empty() {
        let first = searched.stderr.lines().next().unwrap_or_default();
        let first = prefix_noted(first, MAX_LINE_BYTES, |_, _| LINE_TRUNCATED.to_string());
        notes.push(format!("some paths could not be searched: {first}"));
    }
    Ok(searched.output(text, &notes))
}

/// 把模型写的 glob 转成两个程序都接受的形式：开头的 `./` 只是指搜索目录，而 ripgrep 用来匹配 glob
/// 的路径不以它开头。
fn glob_of(raw: &str) -> &str {
    raw.trim().trim_start_matches("./")
}

/// 展开 `glob` 的花括号得到的各个 glob，没有花括号时只有它自己：`*.{ts,tsx}` 得到 `*.ts` 与
/// `*.tsx`。ripgrep 认得花括号，系统的 find 与 grep 不认得。展开出太多时返回错误。
fn alternatives(glob: &str) -> Result<Vec<String>, String> {
    let mut expanded = Vec::new();
    let mut pending = vec![glob.to_string()];
    while let Some(glob) = pending.pop() {
        let Some((before, mut options, after)) = first_braces(&glob) else {
            expanded.push(glob);
            continue;
        };
        // 与 ripgrep 一样，空的选项不算；里面什么也没有的花括号等于不写。
        options.retain(|option| !option.is_empty());
        if options.is_empty() {
            options.push("");
        }
        if expanded.len() + pending.len() + options.len() > MAX_ALTERNATIVES {
            return Err(format!(
                "the braces stand for more than {MAX_ALTERNATIVES} globs; search for fewer of them at a time"
            ));
        }
        pending.extend(options.iter().map(|option| format!("{before}{option}{after}")));
    }
    Ok(expanded)
}

/// `glob` 的第一对花括号之前的部分、其中以逗号分开的选项（可以再含花括号）与之后的部分；
/// 没有成对的花括号时为 `None`。
fn first_braces(glob: &str) -> Option<(&str, Vec<&str>, &str)> {
    let mut options = Vec::new();
    let mut depth = 0usize;
    let (mut opened, mut option_starts) = (0, 0);
    let mut at = 0;
    while let Some(next) = glob[at..].chars().next() {
        match next {
            '{' => {
                depth += 1;
                if depth == 1 {
                    (opened, option_starts) = (at, at + 1);
                }
            }
            ',' if depth == 1 => {
                options.push(&glob[option_starts..at]);
                option_starts = at + 1;
            }
            '}' if depth == 1 => {
                options.push(&glob[option_starts..at]);
                return Some((&glob[..opened], options, &glob[at + 1..]));
            }
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        at += match next {
            // 反斜杠之后的字符与方括号里的字符只代表自己。
            '\\' => 1 + glob[at + 1..].chars().next().map_or(0, char::len_utf8),
            '[' => bracket_len(&glob[at..]).unwrap_or(1),
            _ => next.len_utf8(),
        };
    }
    None
}

/// `glob` 开头的方括号表达式有多长；没有闭合时为 `None`。紧跟在左括号（与取反的 `!`）之后的 `]`
/// 属于集合。
fn bracket_len(glob: &str) -> Option<usize> {
    let set_starts = if glob[1..].starts_with('!') { 2 } else { 1 };
    let first = glob[set_starts..].chars().next()?.len_utf8();
    let closes = glob[set_starts + first..].find(']')?;
    Some(set_starts + first + closes + 1)
}

/// `raw`，缺省或为空白时为 `.`，按 read_file 读路径的方式读取。
fn search_path(raw: Option<&str>) -> &str {
    // 缺省或为空白的路径就是工作目录。
    path_text(raw.unwrap_or_default()).unwrap_or(".")
}

/// 调用要求的上限，最多为 [`MAX_LINES`]（反正一个结果也只能显示这么多）；没有要求时为 `default`。
/// 拒绝零。
fn limit_or(limit: Option<usize>, default: usize) -> Result<usize, String> {
    match limit {
        Some(0) => Err(format!(
            "limit must be at least 1; omit it to use the default of {default}"
        )),
        Some(limit) => Ok(limit.min(MAX_LINES)),
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use async_trait::async_trait;
    use tokio_util::sync::CancellationToken;
    use zx_core::tools::Tool;

    use super::*;
    use crate::builtin::executor::{Captured, CommandOutput};

    /// 一个执行环境，其搜索原样输出 `stdout` 与 `stderr` 并以 0 退出。
    struct Scripted {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    #[async_trait]
    impl Executor for Scripted {
        async fn run(&self, _: &ShellCommand<'_>, _: &CancellationToken) -> Result<CommandOutput, String> {
            Ok(CommandOutput {
                stdout: Captured {
                    bytes: self.stdout.clone(),
                    dropped_bytes: 0,
                },
                stderr: Captured {
                    bytes: self.stderr.clone(),
                    dropped_bytes: 0,
                },
                end: CommandEnd::Exited(0),
            })
        }

        async fn read_file(&self, _: &Path, _: u64) -> Result<Vec<u8>, String> {
            Err("not a file executor".into())
        }

        async fn write_file(&self, _: &Path, _: Vec<u8>) -> Result<(), String> {
            Err("not a file executor".into())
        }
    }

    /// 一个 grep，搜索找到一行，并原样输出 `stderr`。
    fn grep_with(stderr: &[u8]) -> GrepTool {
        grep_printing(b"src/a.rs:1:hit\n", stderr)
    }

    fn grep_printing(stdout: &[u8], stderr: &[u8]) -> GrepTool {
        GrepTool {
            executor: Arc::new(Scripted {
                stdout: stdout.to_vec(),
                stderr: stderr.to_vec(),
            }),
        }
    }

    fn ctx() -> ToolContext {
        ToolContext::new(PathBuf::from("."), CancellationToken::new())
    }

    #[tokio::test]
    async fn the_engine_marker_is_read_from_error_output_that_is_not_utf8() {
        let tool = grep_with(b"zx-engine=grep\n\xff");
        let output = tool.execute(json!({"pattern": "hit"}), &ctx()).await.unwrap();
        assert_eq!(output.details.unwrap()["engine"], "grep", "{}", output.content);
    }

    #[cfg(unix)]
    #[test]
    fn the_line_filter_keeps_the_lines_after_one_that_is_not_utf8() {
        // 若 `cut` 按字符计数，除非让它按字节计数，否则它会在这样的行处停下。
        let script = format!("printf 'one\\n\\351two\\nthree\\n' | {}", first_lines(10));
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("LC_ALL", "en_US.UTF-8")
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"one\n\xe9two\nthree\n", "{output:?}");
    }

    #[cfg(unix)]
    #[test]
    fn the_dot_filter_keeps_the_lines_after_one_that_is_not_utf8() {
        let script = format!("printf './one\\n./\\351two\\n./three\\n' | {WITHOUT_DOT_SLASH}");
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("LC_ALL", "en_US.UTF-8")
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"one\n\xe9two\nthree\n", "{output:?}");
    }

    #[tokio::test]
    async fn the_note_on_grep_in_place_of_ripgrep_says_what_it_left_out() {
        let tool = grep_with(b"zx-engine=grep\n");
        let names = tool
            .execute(json!({"pattern": "hit", "glob": "*.rs"}), &ctx())
            .await
            .unwrap();
        assert!(
            names
                .content
                .contains("so grep searched and .gitignore was not applied]"),
            "{}",
            names.content
        );
        let paths = tool
            .execute(json!({"pattern": "hit", "glob": "src/*.rs"}), &ctx())
            .await
            .unwrap();
        assert!(
            paths
                .content
                .contains("so grep searched and .gitignore and the directories of the glob were not applied]"),
            "{}",
            paths.content
        );
    }

    #[tokio::test]
    async fn a_search_that_found_nothing_says_which_program_searched() {
        let nothing = grep_printing(b"", b"zx-engine=grep\n");
        let output = nothing.execute(json!({"pattern": "hit"}), &ctx()).await.unwrap();
        assert!(
            output
                .content
                .starts_with("No matches found.\n[ripgrep is not installed, so grep searched"),
            "{}",
            output.content
        );
        assert_eq!(output.details.unwrap()["engine"], "grep");

        let with_ripgrep = grep_printing(b"", b"zx-engine=rg\n");
        let output = with_ripgrep.execute(json!({"pattern": "hit"}), &ctx()).await.unwrap();
        assert_eq!(output.content, "No matches found.");
    }

    #[tokio::test]
    async fn finding_no_files_with_ripgrep_says_that_it_leaves_out_ignored_ones() {
        let nothing_from = |stderr: &[u8]| FindTool {
            executor: Arc::new(Scripted {
                stdout: Vec::new(),
                stderr: stderr.to_vec(),
            }),
        };
        let found = async |tool: FindTool| tool.execute(json!({"pattern": ".env"}), &ctx()).await.unwrap().content;

        let with_ripgrep = found(nothing_from(b"zx-engine=rg\n")).await;
        assert_eq!(
            with_ripgrep,
            "No files found.\n[ripgrep leaves out files that .gitignore lists]"
        );
        let with_find = found(nothing_from(b"zx-engine=find\n")).await;
        assert!(
            with_find.starts_with("No files found.\n[ripgrep is not installed, so find searched"),
            "{with_find}"
        );
    }

    #[tokio::test]
    async fn a_search_that_only_produced_errors_reports_them_bounded() {
        // 很多读不了的文件：执行环境最多保留 1 MiB 这样的行。
        let line = "grep: /var/log/x: Permission denied\n";
        let count = MAX_BYTES * 3 / line.len();
        let tool = grep_printing(b"", line.repeat(count).as_bytes());
        let error = tool.execute(json!({"pattern": "hit"}), &ctx()).await.unwrap_err();
        assert!(error.starts_with(line), "{}", &error[..line.len()]);
        assert!(error.len() <= MAX_BYTES + 100, "{} bytes", error.len());
        assert!(
            error.ends_with(&format!("of {count} lines]")),
            "{}",
            &error[error.len() - 60..]
        );
    }

    #[tokio::test]
    async fn the_error_noted_beside_results_is_cut_like_a_line() {
        let stderr = format!("grep: {}: Permission denied", "x".repeat(MAX_BYTES));
        let tool = grep_with(stderr.as_bytes());
        let output = tool.execute(json!({"pattern": "hit"}), &ctx()).await.unwrap();
        assert!(output.content.starts_with("src/a.rs:1:hit\n"), "{}", output.content);
        assert!(output.content.contains(LINE_TRUNCATED), "{}", output.content);
        assert!(
            output.content.len() <= MAX_LINE_BYTES + 100,
            "{} bytes",
            output.content.len()
        );
    }

    #[test]
    fn quoting_leaves_nothing_for_the_shell_to_interpret() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
    }

    #[tokio::test]
    async fn hostile_values_reach_the_programs_as_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        for value in [
            "$(touch pwned)",
            "`touch pwned`",
            "'; touch pwned; '",
            "a\nb; touch pwned",
            "\\'; touch pwned #",
        ] {
            let script = format!("printf '%s' {}", quote(value));
            let output = tokio::process::Command::new("sh")
                .args(["-c", &script])
                .current_dir(dir.path())
                .output()
                .await
                .unwrap();
            assert_eq!(String::from_utf8(output.stdout).unwrap(), value);
            assert!(!dir.path().join("pwned").exists(), "{value:?} ran a command");
        }
    }

    #[test]
    fn long_lines_are_cut_at_a_character_boundary() {
        let line = "界".repeat(MAX_LINE_BYTES);
        let (text, cut) = bound(&format!("short\n{line}\n"));
        assert!(cut);
        let second = text.lines().nth(1).unwrap();
        assert!(second.ends_with(LINE_TRUNCATED), "{second}");
        assert!(second.len() <= MAX_LINE_BYTES + LINE_TRUNCATED.len());
        assert_eq!(bound("a\nb\n"), ("a\nb\n".to_string(), false));
    }

    #[test]
    fn braces_are_expanded_as_ripgrep_reads_them() {
        let expanded = |glob: &str| {
            let mut globs = alternatives(glob).unwrap();
            globs.sort();
            globs
        };
        assert_eq!(expanded("*.rs"), ["*.rs"]);
        assert_eq!(expanded("{a,b}/*.{c,d}"), ["a/*.c", "a/*.d", "b/*.c", "b/*.d"]);
        assert_eq!(expanded("*.{t{s,sx},js}"), ["*.js", "*.ts", "*.tsx"]);
        assert_eq!(expanded("a{,.b}"), ["a.b"], "an empty alternative does not count");
        assert_eq!(expanded("a{}b"), ["ab"]);
        for literal in [r"\{a,b\}", "[{]a,b[}]", "{a,b", "a,b}"] {
            assert_eq!(expanded(literal), [literal]);
        }
        assert!(alternatives(&"{a,b}".repeat(40)).unwrap_err().contains("fewer"));
    }

    #[test]
    fn limits_are_capped_at_what_a_result_can_show() {
        assert_eq!(limit_or(Some(1_000_000), 10), Ok(MAX_LINES));
        assert_eq!(limit_or(None, 10), Ok(10));
    }
}
