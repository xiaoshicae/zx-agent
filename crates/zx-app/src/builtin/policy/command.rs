//! `bash` 工具的命令策略：拒绝的模式与程序。

use async_trait::async_trait;
use zx_core::RunContext;
use zx_core::policy::{PolicyDecision, ToolPolicy};

use super::{BashCall, bash_call, non_empty, normalize};
use crate::builtin::ai::ToolCall;

/// 对每条 `bash` 命令都拒绝的模式，在转小写、合并空白后按子串比较。有意绕过很容易：
/// 黑名单只拦得住最直白的写法，所以绝不能运行的命令需要一条询问的规则，或者靠隔离。`rm -rf /` 和
/// `rm -fr /` 也会被拒绝，但由单独的规则负责：只在 `/` 就是整个路径时拒绝。
pub const DEFAULT_DENIED_PATTERNS: &[&str] = &["--no-preserve-root", "dd if=", ":(){", "> /dev/sd", "> /dev/nvme"];

/// 强制、递归删除根目录的各种写法，在 `/` 就是整个路径时（见 [`AFTER_ROOT`]），对每条 `bash`
/// 命令都拒绝。它们不在 [`DEFAULT_DENIED_PATTERNS`] 中：作为子串，它们也会拒绝删除任何绝对路径，
/// 例如 `rm -rf /tmp/build`。
const ROOT_REMOVALS: &[&str] = &["rm -rf /", "rm -fr /"];

/// 删除根目录的写法中，`/` 之后除了命令结尾还可以跟什么，才算 `/` 就是整个路径：空白、
/// `*`（根目录下的一切），以及结束一个词或一条命令的字符，如 `bash -c "rm -rf /"` 和
/// `rm -rf /; true`。其他字符都表示接着写的是根目录下的路径。
const AFTER_ROOT: &[char] = &[' ', '*', '"', '\'', ';', '&', '|', ')', '`'];

/// 默认对每条 `bash` 命令都拒绝的程序；`init` 或 `telinit` 后跟 `0` 或 `6` 同样拒绝；`mkfs` 也涵盖
/// `mkfs.<type>`。名字作为命令中的一个词计算，去掉引号与反斜杠后按文件名（`/sbin/reboot`）比较。
/// 参数是数据的程序（[`DEFAULT_DATA_ARGUMENT_PROGRAMS`]）的参数不算，所以 `last reboot` 或
/// `grep -i shutdown` 可以运行。与模式一样，有意绕过很容易。
pub const DEFAULT_DENIED_PROGRAMS: &[&str] = &["shutdown", "reboot", "poweroff", "halt", "mkfs"];

/// 默认认为不能运行其他程序的程序：命令行上跟在它们后面的是数据，例如模式或文件名，从来不是命令，
/// 所以那里出现的被拒绝的程序不算。有选项能指定要运行的程序的程序不在其中，
/// 无论它在其他方面多么只读：`rg`（`--pre`）、`man`（`-P`）与 `sort`（`--compress-program`）。
pub const DEFAULT_DATA_ARGUMENT_PROGRAMS: &[&str] = &[
    "grep",
    "egrep",
    "fgrep",
    "zgrep",
    "last",
    "lastb",
    "journalctl",
    "echo",
    "printf",
    "cat",
    "zcat",
    "head",
    "tail",
    "wc",
    "uniq",
    "cut",
    "tr",
    "jq",
    "ls",
    "stat",
    "file",
    "which",
    "whereis",
];

/// 在选项之后运行命令的程序；判断一条命令是否属于参数是数据的程序时，会越过它们往后看。
const WRAPPERS: &[&str] = &["sudo", "doas", "nice", "nohup", "time", "command", "exec", "env"];

/// 结束一条命令并开始另一条，或在另一条命令里开始一条命令的字符。
const COMMAND_SEPARATORS: &[char] = &['|', ';', '&', '(', ')', '{', '}', '`', '\n', '\r'];

/// `word` 最后一个 `/` 之后的部分。
fn file_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// 按程序名的比较方式处理后的 `text`：去掉首尾空白，取文件名并转小写。
fn program_name(text: &str) -> String {
    file_name(text.trim()).to_lowercase()
}

/// `word` 是否为命令设置 shell 变量，如 `LANG=C sort`。
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// `normalized`（已转小写、合并空白的命令）中含有的、`/` 之后没有任何路径部分的 [`ROOT_REMOVALS`]
/// 写法。
fn root_removal(normalized: &str) -> Option<&'static str> {
    ROOT_REMOVALS.iter().copied().find(|spelling| {
        // 第一段之后的每一段都紧接在这个写法的某次出现之后开始。
        normalized
            .split(spelling)
            .skip(1)
            .any(|rest| rest.chars().next().is_none_or(|next| AFTER_ROOT.contains(&next)))
    })
}

/// `bash` 工具的策略：每条命令都要对照拒绝的模式、根目录删除与拒绝的程序检查；其他命令一律允许。
/// 模式与程序取 [`DEFAULT_DENIED_PATTERNS`] 和 [`DEFAULT_DENIED_PROGRAMS`]，再加上宿主添加的，
/// 宿主了解自己的环境。
pub struct CommandPolicy {
    denied_patterns: Vec<String>,
    /// 程序名，已转小写。
    denied_programs: Vec<String>,
    /// 程序名，已转小写。
    data_argument_programs: Vec<String>,
}

impl Default for CommandPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandPolicy {
    /// 使用默认的拒绝模式、拒绝程序与参数是数据的程序的策略。
    pub fn new() -> Self {
        Self {
            denied_patterns: non_empty(DEFAULT_DENIED_PATTERNS, normalize),
            denied_programs: non_empty(DEFAULT_DENIED_PROGRAMS, program_name),
            data_argument_programs: non_empty(DEFAULT_DATA_ARGUMENT_PROGRAMS, program_name),
        }
    }

    /// 添加要在每条命令中拒绝的子串，比较方式与默认的相同：转小写，每段连续空白换成一个空格；
    /// 空串会被忽略，因为每条命令都含有空文本。
    pub fn deny_also(mut self, patterns: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        self.denied_patterns.extend(non_empty(patterns, normalize));
        self
    }

    /// 添加无论命令在何处运行都要拒绝的程序，比较方式与默认的相同：作为一个词、按文件名、
    /// 不区分大小写；空名字会被忽略。由多个词组成的名字永远不会匹配；要拒绝这样的文本，用
    /// [`deny_also`](Self::deny_also)。
    pub fn deny_programs_also(mut self, programs: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        self.denied_programs.extend(non_empty(programs, program_name));
        self
    }

    /// 添加参数是数据的程序，让其参数中出现的被拒绝的程序不算，比较方式与默认的相同。
    /// 只用于不能运行其他程序的程序：能运行的（例如通过某个选项）会让被拒绝的程序得以运行。
    pub fn data_argument_programs_also(mut self, programs: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        self.data_argument_programs.extend(non_empty(programs, program_name));
        self
    }

    /// 对一条 shell 命令作出决定。
    pub fn evaluate(&self, command: &str) -> PolicyDecision {
        let normalized = normalize(command);
        if let Some(pattern) = self
            .denied_patterns
            .iter()
            .find(|pattern| normalized.contains(pattern.as_str()))
        {
            return PolicyDecision::Deny(format!("command matches the denied pattern {pattern:?}"));
        }
        if let Some(spelling) = root_removal(&normalized) {
            return PolicyDecision::Deny(format!("command matches the denied pattern {spelling:?}"));
        }
        if let Some(program) = self.denied_program(command) {
            return PolicyDecision::Deny(format!("command runs the denied program {program:?}"));
        }
        PolicyDecision::Allow
    }

    /// 对 `call` 的决定：除 `bash` 外的工具一律允许，没有命令的 bash 调用被拒绝。
    pub fn decision(&self, call: &ToolCall) -> PolicyDecision {
        match bash_call(call) {
            BashCall::Other => PolicyDecision::Allow,
            BashCall::NoCommand => PolicyDecision::Deny("missing \"command\" argument".to_string()),
            BashCall::Command(command) => self.evaluate(command),
        }
    }

    /// `command` 运行的第一个被拒绝的程序，以从词上能判断的为限。
    fn denied_program(&self, command: &str) -> Option<String> {
        let lowered = command.to_lowercase();
        for part in lowered.split(COMMAND_SEPARATORS) {
            // 引号与反斜杠只改变 shell 如何切分词，不改变字母。
            let words: Vec<String> = part
                .split_whitespace()
                .map(|word| word.chars().filter(|c| !matches!(c, '"' | '\'' | '\\')).collect())
                .collect();
            let mut rest = words
                .iter()
                .map(String::as_str)
                .skip_while(|word| is_assignment(word))
                .map(file_name);
            let mut program = rest.next();
            while program.is_some_and(|name| WRAPPERS.contains(&name)) {
                program = rest.find(|word| !word.starts_with('-') && !is_assignment(word));
            }
            if program.is_some_and(|name| self.data_argument_programs.iter().any(|listed| listed == name)) {
                continue;
            }
            let names: Vec<&str> = words.iter().map(|word| file_name(word)).collect();
            for (index, name) in names.iter().enumerate() {
                let runlevel = matches!(*name, "init" | "telinit") && matches!(names.get(index + 1), Some(&"0" | &"6"));
                let denied = self.denied_programs.iter().any(|listed| listed == name);
                if denied || name.starts_with("mkfs.") || runlevel {
                    return Some(name.to_string());
                }
            }
        }
        None
    }
}

#[async_trait]
impl ToolPolicy for CommandPolicy {
    async fn check(&self, call: &ToolCall, _ctx: &RunContext) -> PolicyDecision {
        self.decision(call)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::builtin::policy::test_support::{call, denied};

    #[test]
    fn denied_patterns_apply_and_other_commands_run() {
        let policy = CommandPolicy::new();
        assert_eq!(policy.evaluate("df -h"), PolicyDecision::Allow);
        assert!(denied(&policy.evaluate("sudo  RM -RF  /")));
        assert!(denied(&policy.evaluate("systemctl reboot")));
    }

    #[test]
    fn an_empty_denied_pattern_denies_nothing() {
        let policy = CommandPolicy::new().deny_also(["", "  "]);
        assert_eq!(policy.evaluate("df -h"), PolicyDecision::Allow);
    }

    #[test]
    fn removing_the_root_is_denied_wherever_its_slash_ends_the_path() {
        let policy = CommandPolicy::new();
        for command in [
            "rm -rf /",
            "rm -rf /*",
            "rm -rf / ",
            "rm -fr /",
            "rm -rf / /tmp/build",
            "rm -rf /tmp/build && rm -rf /",
            "rm -rf /; echo done",
            "bash -c \"rm -rf /\"",
            "ssh host 'rm -fr /'",
            "(cd /srv && rm -rf /)",
        ] {
            assert!(denied(&policy.evaluate(command)), "{command}");
        }
    }

    #[test]
    fn removing_a_path_below_the_root_is_allowed() {
        let policy = CommandPolicy::new();
        for command in [
            "rm -rf /tmp/build",
            "rm -fr /var/cache/app",
            "rm -rf /tmp/build /tmp/out",
            "cd /srv/app && rm -rf /srv/app/target",
        ] {
            assert_eq!(policy.evaluate(command), PolicyDecision::Allow, "{command}");
        }
    }

    #[test]
    fn programs_that_can_run_another_are_not_taken_to_only_read() {
        let policy = CommandPolicy::new();
        for command in [
            "rg --pre reboot pattern",
            "man -P reboot ls",
            "sort --compress-program reboot big.log",
        ] {
            assert!(denied(&policy.evaluate(command)), "{command}");
        }
    }

    #[test]
    fn extra_denied_patterns_apply_to_every_command() {
        let policy = CommandPolicy::new().deny_also(["kubectl delete"]);
        assert!(denied(&policy.evaluate("KUBECTL  delete pod x")));
        assert_eq!(policy.evaluate("kubectl get pods"), PolicyDecision::Allow);
    }

    #[test]
    fn extra_denied_programs_apply_like_the_default_ones() {
        let policy = CommandPolicy::new().deny_programs_also([" /usr/bin/Kubectl ", "", "two words"]);
        for command in [
            "kubectl delete pod x",
            "sudo /usr/local/bin/KUBECTL get pods",
            "uptime; kubectl",
        ] {
            assert!(denied(&policy.evaluate(command)), "{command}");
        }
        // 与默认的一样，参数是数据的程序的参数不算。
        assert_eq!(policy.evaluate("grep kubectl notes.txt"), PolicyDecision::Allow);
        // 默认拒绝的程序仍然有效。
        assert!(denied(&policy.evaluate("reboot")));
        // 由多个词组成的名字不匹配任何单个词。
        assert_eq!(policy.evaluate("two words"), PolicyDecision::Allow);
    }

    #[test]
    fn extra_data_argument_programs_make_the_words_after_them_data() {
        let command = "zstdcat reboot | head";
        assert!(denied(&CommandPolicy::new().evaluate(command)));
        let policy = CommandPolicy::new().data_argument_programs_also(["ZSTDCAT"]);
        assert_eq!(policy.evaluate(command), PolicyDecision::Allow);
        // 只在那个程序运行处生效：这个词出现在另一个程序的命令里时仍然算数。
        assert!(denied(&policy.evaluate("zstdcat log | xargs reboot")));
    }

    #[test]
    fn power_programs_are_denied_wherever_a_command_starts() {
        let policy = CommandPolicy::new();
        for command in [
            "reboot",
            "sudo reboot",
            "sudo -u root reboot",
            "/sbin/re''boot",
            "sudo systemctl re\\boot",
            "systemctl --no-wall poweroff",
            "shutdown -h now",
            "timeout -s KILL 5 halt",
            "find / -exec reboot \\;",
            "xargs reboot",
            "bash -c \"reboot\"",
            "init 6",
            "sudo telinit 0",
            "mkfs.ext4 /dev/sdb1",
            "uptime; reboot",
            "uptime && reboot",
            "uptime | poweroff",
            "echo `reboot`",
            "echo $(reboot)",
            "(reboot)",
            "{ reboot; }",
            "uptime\nreboot",
        ] {
            assert!(denied(&policy.evaluate(command)), "{command}");
        }
    }

    #[test]
    fn power_words_in_arguments_of_data_argument_programs_are_allowed() {
        let policy = CommandPolicy::new();
        for command in [
            "kubectl get pods -n asphalt-prod",
            "last reboot",
            "journalctl -b -1 --no-pager | grep -i reboot | tail -n 20",
            "kubectl get events -A | grep -i shutdown",
            "grep -c 'graceful shutdown' /var/log/app.log",
            "sudo grep -i reboot /var/log/syslog",
            "LANG=C env TZ=UTC grep -c shutdown /var/log/syslog",
            "systemctl status reboot.target",
            "kubectl logs reboot-job-1",
        ] {
            assert_eq!(policy.evaluate(command), PolicyDecision::Allow, "{command}");
        }
    }

    #[test]
    fn only_bash_is_checked() {
        let policy = CommandPolicy::new();
        assert_eq!(
            policy.decision(&call("read_file", json!({"path": "/etc/hosts"}))),
            PolicyDecision::Allow
        );
        assert!(denied(&policy.decision(&call("bash", json!({})))));
    }
}
