//! 在规则原本会询问时不经询问即可运行的 bash 命令，以及其他命令要询问的原因。

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;

use super::{collapse_whitespace, non_empty, normalize};
use crate::text::clip;

/// [`Uncovered::Unlisted`] 引用的管道段最多的字符数：足以看出是哪一段，而审批时会显示整条命令。
const MAX_QUOTED_SEGMENT_CHARS: usize = 60;

/// 不经询问即批准的命令中，除字母、数字与空白外可以含有的标点。这些标点都不能让 shell
/// 运行或读取字面所写之外的东西；其他任何字符都要询问，例如引号与 `\`（会让词躲过这些检查）、
/// `$`（展开）、`*`、`?` 与 `[`（文件名）、`{`（花括号展开）、圆括号、`#`，以及 `;`、`&`、``
/// ` ``、`>`、`<`（串接与重定向）。
const PLAIN_PUNCTUATION: &[char] = &['-', '_', '.', '/', ':', '=', ',', '@', '+', '|', '^', '~', '!'];

/// 某个程序的命令可以带着、仍不经询问即可运行的选项，例如 kubectl 的只读选项。
/// 一个程序的哪些选项只是选择读什么，属于关于那个程序的知识，所以来自配置，不来自本 crate。
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ProgramOptions {
    /// 去掉开头 `--` 的长选项，例如 `namespace`；`--namespace=prod` 算作 `namespace`。
    pub long: Vec<String>,
    /// 带值的单字母选项，值紧跟其后或直接相连（`-oyaml`）。
    pub short_with_value: Vec<char>,
    /// 不带值的单字母选项；每个必须单独写（`-A`，而不是 `-Ap`）。
    pub short_flags: Vec<char>,
}

impl ProgramOptions {
    /// 检查每个选项都能匹配命令：长选项名不带开头的短横线、`=` 或空白，短选项是单个字母或数字，
    /// 且没有字母既是标志又是带值的选项。违反这些规则的选项永远不会匹配，只会让更多命令需要询问。
    /// 错误中写出第一个这样的选项。
    pub fn validate(&self) -> Result<(), String> {
        for name in &self.long {
            if name.is_empty() || name.starts_with('-') || name.contains(|c: char| c.is_whitespace() || c == '=') {
                return Err(format!(
                    "long option {name:?} must be a name without leading dashes, `=` or whitespace, such as \"namespace\""
                ));
            }
        }
        for letter in self.short_with_value.iter().chain(&self.short_flags) {
            if !letter.is_ascii_alphanumeric() {
                return Err(format!("short option {letter:?} must be a letter or digit"));
            }
        }
        match self
            .short_flags
            .iter()
            .find(|letter| self.short_with_value.contains(letter))
        {
            Some(letter) => Err(format!("{letter:?} cannot be both a flag and an option with a value")),
            None => Ok(()),
        }
    }

    /// `option`（以 `-` 开头的词）是否属于这些选项。选项保留大小写：一个程序的 `-A` 与 `-a`
    /// 可能不同。
    fn allows(&self, option: &str) -> bool {
        if let Some(long) = option.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            return self.long.iter().any(|allowed| allowed == name);
        }
        let mut letters = option.chars().skip(1);
        match letters.next() {
            Some(flag) if self.short_flags.contains(&flag) => letters.next().is_none(),
            Some(flag) => self.short_with_value.contains(&flag),
            None => false,
        }
    }
}

/// bash 命令中 [`AutoApprove`] 列表没有涵盖、因而让命令需要询问的部分：按那里所列条件的顺序，
/// 取找到的第一个。它的文本告诉审批的人这条命令为什么没有被自动批准。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Uncovered {
    /// 不是字母、数字、空白或普通标点的字符，例如引号、`$` 或 `>`。
    Syntax(char),
    /// URL（`://`）。
    Url,
    /// [`except`](AutoApprove::except) 中的某个文本，按比较时的形式给出。
    Excepted(String),
    /// 不以任何一个前缀开头的管道段，空白已合并。
    Unlisted(String),
    /// 某段带了、但该段程序的 [`options`](AutoApprove::options) 没有列出的选项，
    /// 程序名按查找时的形式给出。
    Option { program: String, option: String },
}

impl fmt::Display for Uncovered {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(character) => write!(
                formatter,
                "it contains {character:?}, which can change what the shell runs"
            ),
            Self::Url => write!(formatter, "it contains a URL"),
            Self::Excepted(text) => write!(formatter, "it contains {text:?}, which keeps commands asking"),
            Self::Unlisted(segment) => write!(
                formatter,
                "{:?} starts with none of the auto-approved commands",
                clip(segment, MAX_QUOTED_SEGMENT_CHARS)
            ),
            Self::Option { program, option } => {
                write!(formatter, "{option} is not among the options listed for {program}")
            }
        }
    }
}

/// 在规则原本会要求审批时不经询问即可运行的 bash 命令。
///
/// 一条命令只有同时满足以下所有条件才被涵盖：
/// - 它是用 `|` 连接的管道，每一段都以列出的某个前缀开头，比较时合并空白、按书写的大小写：
///   在文件名区分大小写的地方，`HEAD` 与 `head` 是不同的程序；
/// - 它只由字母、数字、空白和标点 `- _ . / : = , @ + | ^ ~ !` 组成，因此没有引用、转义、展开或其他
///   shell 语法能改变运行的内容；
/// - 它不含 URL（`://`），也不含任何 [`except`](Self::except) 文本；
/// - 运行设有 [`options`](Self::options) 的程序的段只带这些选项。
///
/// 这项检查是词法上的：它只决定是否询问，从不把拒绝变成批准。它不了解任何具体程序：
/// 一个程序的哪些选项可以不经询问就传，属于配置。[`uncovered`](Self::uncovered)
/// 说明命令没有满足哪个条件。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoApprove {
    /// 合并了空白的前缀，保留给出时的大小写。
    prefixes: Vec<String>,
    /// 让命令仍需询问的规范化文本。
    except: Vec<String>,
    /// 小写的程序名，以及这些程序的段可以带的选项。
    options: BTreeMap<String, ProgramOptions>,
}

impl AutoApprove {
    /// 以 `prefixes` 中某个前缀（例如 `grep`）开头、大小写也相同的命令。空列表不涵盖任何命令。
    pub fn new(prefixes: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        Self {
            prefixes: non_empty(prefixes, collapse_whitespace),
            except: Vec::new(),
            options: BTreeMap::new(),
        }
    }

    /// 无论出现在命令何处都让命令仍需询问的文本，比较时合并空白、不区分大小写，例如
    /// `secret`（它也匹配 `secrets` 和 `SECRET`）。
    pub fn except(mut self, texts: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        self.except.extend(non_empty(texts, normalize));
        self
    }

    /// 把运行 `program` 的段（首个词比较时不区分大小写）限制为只能带 `options`：
    /// 其他任何选项都要询问。没有设置选项的程序，其段可以带任何选项。
    /// 对同一程序的第二次调用替换第一次的设置。先用 [`ProgramOptions::validate`] 检查 `options`：
    /// 它拒绝的选项永远不会匹配。
    pub fn options(mut self, program: &str, options: ProgramOptions) -> Self {
        self.options.insert(normalize(program), options);
        self
    }

    /// 是否没有列出任何前缀，因而每条命令都要询问。
    pub(super) fn is_empty(&self) -> bool {
        self.prefixes.is_empty()
    }

    /// `command` 中这个列表没有涵盖、因而让它需要询问的部分；可以不经询问运行时为 `None`。
    /// 空列表不涵盖任何命令。
    pub fn uncovered(&self, command: &str) -> Option<Uncovered> {
        if let Some(character) = command
            .chars()
            .find(|&c| !(c.is_alphanumeric() || c == ' ' || c == '\t' || PLAIN_PUNCTUATION.contains(&c)))
        {
            return Some(Uncovered::Syntax(character));
        }
        let normalized = normalize(command);
        if normalized.contains("://") {
            return Some(Uncovered::Url);
        }
        if let Some(text) = self.except.iter().find(|text| normalized.contains(text.as_str())) {
            return Some(Uncovered::Excepted(text.clone()));
        }
        // 命令里没有引号，所以每个 `|` 都分隔两段。
        command.split('|').find_map(|raw| {
            let segment = collapse_whitespace(raw);
            if self.prefixes.iter().any(|prefix| begins_with(&segment, prefix)) {
                self.unlisted_option(&segment)
            } else {
                Some(Uncovered::Unlisted(segment))
            }
        })
    }

    /// 管道段（空白已合并）带了、但其程序不允许带的第一个选项。与前缀不同，
    /// 程序按不区分大小写的方式查找：这只会让更多的段受选项列表约束。
    fn unlisted_option(&self, segment: &str) -> Option<Uncovered> {
        let mut words = segment.split(' ');
        let program = words.next()?.to_lowercase();
        let options = self.options.get(&program)?;
        let option = words
            .filter(|word| word.starts_with('-'))
            .find(|option| !options.allows(option))?;
        Some(Uncovered::Option {
            program,
            option: option.to_string(),
        })
    }
}

/// 管道段是否以 `prefix` 开头且在词的边界结束。两者都已合并空白、保留大小写。
fn begins_with(segment: &str, prefix: &str) -> bool {
    segment
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_uncovered_command_says_what_keeps_it_asking() {
        let list = AutoApprove::new(["kubectl get", "grep"])
            .except(["Secret"])
            .options("kubectl", kubectl_read_only());
        for (command, uncovered) in [
            ("grep x app.log > copy", Uncovered::Syntax('>')),
            ("grep \"a b\" app.log", Uncovered::Syntax('"')),
            ("grep a\nrm b", Uncovered::Syntax('\n')),
            ("kubectl get -f https://example.com/pods.yaml", Uncovered::Url),
            ("kubectl get SECRETS -A", Uncovered::Excepted("secret".into())),
            ("kubectl get pods |  rm  -rf x", Uncovered::Unlisted("rm -rf x".into())),
            (
                "kubectl get pods -n prod -w",
                Uncovered::Option {
                    program: "kubectl".into(),
                    option: "-w".into(),
                },
            ),
        ] {
            assert_eq!(list.uncovered(command), Some(uncovered), "{command}");
        }
        assert_eq!(list.uncovered("kubectl get pods -n prod | grep web"), None);
        // 空列表什么也不涵盖，并说明它发现哪一段未列出。
        assert_eq!(
            AutoApprove::default().uncovered("ls"),
            Some(Uncovered::Unlisted("ls".into()))
        );
    }

    #[test]
    fn why_a_command_asks_is_told_in_words_for_the_approver() {
        for (uncovered, text) in [
            (
                Uncovered::Syntax('$'),
                "it contains '$', which can change what the shell runs",
            ),
            (Uncovered::Url, "it contains a URL"),
            (
                Uncovered::Excepted("secret".into()),
                "it contains \"secret\", which keeps commands asking",
            ),
            (
                Uncovered::Unlisted("rm -rf x".into()),
                "\"rm -rf x\" starts with none of the auto-approved commands",
            ),
            (
                Uncovered::Option {
                    program: "kubectl".into(),
                    option: "--raw".into(),
                },
                "--raw is not among the options listed for kubectl",
            ),
        ] {
            assert_eq!(uncovered.to_string(), text);
        }
        // 长的段只引用到足以看出是哪一段为止。
        let long = Uncovered::Unlisted("x".repeat(MAX_QUOTED_SEGMENT_CHARS + 1)).to_string();
        assert!(
            long.starts_with(&format!("\"{}...\"", "x".repeat(MAX_QUOTED_SEGMENT_CHARS))),
            "{long}"
        );
    }

    #[test]
    fn program_options_that_cannot_match_a_command_are_invalid() {
        for (options, expected) in [
            (
                ProgramOptions {
                    long: vec!["--namespace".into()],
                    ..ProgramOptions::default()
                },
                "without leading dashes",
            ),
            (
                ProgramOptions {
                    long: vec!["output=json".into()],
                    ..ProgramOptions::default()
                },
                "`=` or whitespace",
            ),
            (
                ProgramOptions {
                    short_flags: vec!['-'],
                    ..ProgramOptions::default()
                },
                "letter or digit",
            ),
            (
                ProgramOptions {
                    short_flags: vec!['n'],
                    short_with_value: vec!['n'],
                    ..ProgramOptions::default()
                },
                "both a flag and an option with a value",
            ),
        ] {
            let error = options.validate().unwrap_err();
            assert!(error.contains(expected), "{options:?}: {error}");
        }
        assert_eq!(kubectl_read_only().validate(), Ok(()));
    }

    #[test]
    fn auto_approval_covers_listed_read_only_pipelines() {
        let list = AutoApprove::new(["kubectl get", "grep", "jq"]);
        for command in [
            "kubectl get pods -A | grep -v Running",
            "kubectl  get\tpods -n prod",
            "kubectl get pods -o json | jq -s .",
            "grep -s error app.log",
        ] {
            assert!(list.uncovered(command).is_none(), "{command}");
        }
    }

    #[test]
    fn auto_approval_tells_programs_apart_by_case() {
        // 在文件名区分大小写的地方，`HEAD` 与 `head` 是两个程序。
        let list = AutoApprove::new(["head", "kubectl get"]);
        for command in [
            "HEAD x",
            "Head -n 1 app.log",
            "KUBECTL  get\tpods -n prod",
            "kubectl GET pods",
            "kubectl get pods | HEAD",
        ] {
            assert!(list.uncovered(command).is_some(), "{command}");
        }
        assert!(list.uncovered("head -n 1 app.log").is_none());
        let upper = AutoApprove::new(["HEAD"]);
        assert!(upper.uncovered("HEAD x").is_none());
        assert!(upper.uncovered("head x").is_some());
    }

    #[test]
    fn auto_approval_asks_for_commands_beyond_the_list() {
        let list = AutoApprove::new(["kubectl get", "grep"]);
        for command in [
            "kubectl delete pod x",
            "kubectl get pods | kubectl delete pod x",
            "grepx error",
            "grep a || grep b",
            "kubectl get pods; rm x",
            "kubectl get pods && rm x",
            "grep x $(cat list)",
            "grep x app.log > copy",
            "grep a\nrm b",
        ] {
            assert!(list.uncovered(command).is_some(), "{command}");
        }
        assert!(AutoApprove::default().uncovered("grep x").is_some());
    }

    /// kubectl 的只读选项，按部署的 agent 列出它们的方式给出；本 crate 一个也不知道。
    fn kubectl_read_only() -> ProgramOptions {
        ProgramOptions {
            long: [
                "namespace",
                "context",
                "all-namespaces",
                "output",
                "selector",
                "field-selector",
                "sort-by",
                "container",
                "previous",
                "since",
                "tail",
            ]
            .map(String::from)
            .to_vec(),
            short_with_value: vec!['n', 'o', 'l', 'c'],
            short_flags: vec!['A', 'p'],
        }
    }

    fn kubectl_list(prefixes: &[&str]) -> AutoApprove {
        AutoApprove::new(prefixes)
            .except(["secret"])
            .options("kubectl", kubectl_read_only())
    }

    #[test]
    fn auto_approval_asks_for_urls_listed_texts_and_unlisted_options() {
        let list = kubectl_list(&["kubectl get", "grep"]);
        for command in [
            "kubectl get secret db -o yaml",
            "kubectl get SECRETS -A",
            "kubectl get -f https://example.com/pods.yaml",
            "grep -r token https://example.com",
            "kubectl get pods --server=https://example.com",
            "kubectl get pods --server example.com:443",
            "kubectl get pods -s example.com:443",
            "kubectl get pods -sexample.com:443",
            "kubectl get pods -As example.com:443",
            "kubectl get pods --kubeconfig /tmp/other",
            "kubectl get pods --token abc",
            "kubectl get pods --insecure-skip-tls-verify",
        ] {
            assert!(list.uncovered(command).is_some(), "{command}");
        }
    }

    #[test]
    fn a_program_given_no_options_passes_any_option() {
        // kubectl 的选项只约束 kubectl。
        assert!(
            kubectl_list(&["kubectl get", "grep"])
                .uncovered("grep --server x app.log")
                .is_none()
        );
        assert!(
            AutoApprove::new(["kubectl get"])
                .uncovered("kubectl get pods --raw /api")
                .is_none()
        );
        assert!(
            kubectl_list(&["kubectl get"])
                .uncovered("kubectl get pods --raw /api")
                .is_some()
        );
    }

    #[test]
    fn options_given_again_for_a_program_replace_the_earlier_ones() {
        let list = kubectl_list(&["kubectl get"]).options(
            "KUBECTL",
            ProgramOptions {
                long: vec!["raw".into()],
                ..ProgramOptions::default()
            },
        );
        assert!(list.uncovered("kubectl get --raw /api").is_none());
        assert!(list.uncovered("kubectl get pods -n prod").is_some());
    }

    #[test]
    fn a_programs_options_limit_it_however_its_name_is_cased() {
        // 前缀让 `Kubectl` 可以运行；它可以带的选项是为 kubectl 列出的那些。
        let list = AutoApprove::new(["Kubectl get"]).options("kubectl", kubectl_read_only());
        assert!(list.uncovered("Kubectl get pods -n prod").is_none());
        assert!(list.uncovered("Kubectl get pods --raw /api").is_some());
    }

    #[test]
    fn auto_approval_asks_when_quoting_or_expansion_could_change_a_word() {
        let list = AutoApprove::new(["kubectl get", "grep"]);
        for command in [
            "kubectl get sec\"\"rets -A -o yaml",
            "kubectl get sec''rets -A -o yaml",
            "kubectl get sec\\rets -A -o yaml",
            "kubectl get sec${X}rets -A -o yaml",
            "kubectl get s?crets -A",
            "kubectl get s[e]crets -A",
            "kubectl get sec{r,}ets -A",
            "kubectl get pods \"--server=evil.example:443\"",
            "kubectl get pods --ser''ver=evil.example:443",
            "kubectl get pods \"-s\" evil.example:443",
            "kubectl get --raw \"https:\"//evil.example/x",
            "grep error app.log # note",
        ] {
            assert!(list.uncovered(command).is_some(), "{command}");
        }
    }

    #[test]
    fn auto_approval_asks_for_options_the_program_does_not_list() {
        let list = kubectl_list(&["kubectl get", "kubectl version", "kubectl logs"]);
        for command in [
            "kubectl version --client --profile=heap --profile-output=/home/u/.bashrc",
            "kubectl get pods --cache-dir=/home/u/.kube",
            "kubectl get --raw /api/v1/namespaces/default/pods",
            "kubectl get pods --context remote --user other-admin",
            "kubectl get pods --cluster other",
            "kubectl get pods --as=system:admin",
            "kubectl get pods -v=9",
            "kubectl get -f pods.yaml",
            "kubectl get pods -w",
            "kubectl get pods -Ap",
            "kubectl logs web --insecure-skip-tls-verify-backend",
        ] {
            assert!(list.uncovered(command).is_some(), "{command}");
        }
    }

    #[test]
    fn auto_approval_covers_options_the_program_lists() {
        let list = kubectl_list(&["kubectl get", "kubectl logs", "kubectl top", "grep"]);
        for command in [
            "kubectl get pods -n kube-system -o wide",
            "kubectl get pods -nkube-system -oyaml",
            "kubectl get pods --namespace=prod --context=remote --sort-by=.metadata.name",
            "kubectl get pods -A -l app=web,tier=api --field-selector=status.phase!=Running",
            "kubectl logs web-1 -c app --previous --tail=200 --since=1h",
            "kubectl top pods -A --sort-by=cpu",
            "grep -i ^error ~/logs/app.log",
        ] {
            assert!(list.uncovered(command).is_none(), "{command}");
        }
    }
}
