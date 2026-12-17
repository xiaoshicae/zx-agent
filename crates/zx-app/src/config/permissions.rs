//! agent 的 `[permissions]`：哪些工具要询问，哪些调用不经询问就执行，哪些被拒绝。这里只有语法；
//! 决定由 [`zx_agent::builtin::policy`] 中的策略做出：`CommandPolicy` 负责被拒绝的命令，
//! `RulePolicy` 负责要询问或被拒绝的工具，`AutoApprove` 负责允许的命令。
//!
//! 条目是一个工具名（内置工具或 MCP 工具 `<server>__<tool>`），或 `bash(<text>)`。`allow` 中的
//! `bash(...)` 条目匹配以该文本开头的命令，区分大小写；`deny` 中的匹配在任意位置含有该文本的命令，
//! 不区分大小写。

use std::collections::BTreeMap;

use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use zx_agent::builtin::policy::{AutoApprove, ProgramOptions};

/// `allow` 或 `deny` 中的一个条目。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    /// 一个工具，按模型调用它时用的名字。
    Tool(String),
    /// bash 命令，按一段文本：在 `allow` 中是前缀，在 `deny` 中是子串。
    Bash(String),
}

/// agent 检查过的 `[permissions]`。
#[derive(Debug, Default)]
pub(crate) struct Permissions {
    /// 调用需要人审批的工具；在没有人能回答的地方被拒绝。
    pub(crate) ask: Vec<String>,
    /// 不经询问就执行的命令（按前缀），以及不经询问就执行的 MCP 工具。
    allow: Vec<Entry>,
    /// 让允许的命令仍然要询问的文本，比较时不区分大小写，例如 `secret`。
    pub(crate) allow_except: Vec<String>,
    /// 对某个程序（例如 kubectl），允许的命令可以传的选项；其他选项要询问。
    /// 未列出的程序可以传任何选项。
    pub(crate) allow_options: BTreeMap<String, ProgramOptions>,
    /// 不论其他设置怎么说都拒绝的工具，以及含有某段文本的命令。
    deny: Vec<Entry>,
    /// 不询问任何人：本该等待审批的调用直接执行，拒绝规则与命令策略仍然生效。
    /// 只能用在执行环境隔离命令的地方（例如容器，由装配检查），且不能与 `ask` 同时使用。
    pub(crate) approve_all: bool,
}

/// 文件中写的 `[permissions]`。它设置的每个键整体替换继承的值，但 `allowOptions`
/// 只替换它列出的那些程序的条目。
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct RawPermissions {
    ask: Option<Vec<String>>,
    allow: Option<Vec<String>>,
    allow_except: Option<Vec<String>>,
    allow_options: BTreeMap<String, ProgramOptions>,
    deny: Option<Vec<String>>,
    approve_all: Option<bool>,
}

impl RawPermissions {
    /// 把这些值叠加在 `permissions` 之上，并检查每个条目的语法。
    pub(super) fn apply(self, permissions: &mut Permissions) -> Result<()> {
        let Self {
            ask,
            allow,
            allow_except,
            allow_options,
            deny,
            approve_all,
        } = self;
        if let Some(ask) = ask {
            for tool in &ask {
                ensure!(
                    !tool.starts_with("bash("),
                    "permissions.ask: {tool:?}: ask names tools, such as \"bash\"; to let some commands run without asking, add bash(<command>) to permissions.allow"
                );
                ensure!(!tool.trim().is_empty(), "permissions.ask: an entry must not be empty");
            }
            permissions.ask = ask;
        }
        if let Some(allow) = allow {
            permissions.allow = entries("allow", allow)?;
        }
        if let Some(texts) = allow_except {
            ensure!(
                texts.iter().all(|text| !text.trim().is_empty()),
                "permissions.allowExcept: an entry must not be empty"
            );
            permissions.allow_except = texts;
        }
        permissions.allow_options.extend(allow_options);
        if let Some(deny) = deny {
            permissions.deny = entries("deny", deny)?;
        }
        if let Some(approve_all) = approve_all {
            permissions.approve_all = approve_all;
        }
        Ok(())
    }
}

/// `permissions.<key>` 的条目。
fn entries(key: &str, values: Vec<String>) -> Result<Vec<Entry>> {
    values.into_iter().map(|value| entry(key, value)).collect()
}

/// 工具名或 `bash(<text>)`，文本不能为空。
fn entry(key: &str, value: String) -> Result<Entry> {
    let trimmed = value.trim();
    ensure!(!trimmed.is_empty(), "permissions.{key}: an entry must not be empty");
    if let Some(inner) = trimmed.strip_prefix("bash(") {
        let Some(text) = inner.strip_suffix(')') else {
            bail!("permissions.{key}: {value:?} has no closing parenthesis; write bash(<command>)");
        };
        ensure!(
            !text.trim().is_empty(),
            "permissions.{key}: {value:?} names no command; write bash(<command>)"
        );
        return Ok(Entry::Bash(text.to_string()));
    }
    ensure!(
        !trimmed.contains(['(', ')']),
        "permissions.{key}: {value:?} is neither a tool name nor bash(<command>)"
    );
    Ok(Entry::Tool(value))
}

impl Permissions {
    /// 不经询问就执行的命令前缀。
    pub(crate) fn allowed_commands(&self) -> Vec<String> {
        bash_texts(&self.allow)
    }

    /// 不经询问就运行的工具：MCP 工具，否则它们要询问。
    pub(crate) fn allowed_tools(&self) -> Vec<String> {
        tool_names(&self.allow)
    }

    /// 含有这些文本的命令被拒绝。
    pub(crate) fn denied_commands(&self) -> Vec<String> {
        bash_texts(&self.deny)
    }

    /// 被拒绝的工具。
    pub(crate) fn denied_tools(&self) -> Vec<String> {
        tool_names(&self.deny)
    }

    /// 这些权限允许不经询问就执行的 bash 命令，供审批规则使用。
    pub(crate) fn auto_approval(&self) -> AutoApprove {
        self.allow_options.iter().fold(
            AutoApprove::new(self.allowed_commands()).except(&self.allow_except),
            |list, (program, options)| list.options(program, options.clone()),
        )
    }

    /// 检查：批准所有调用时 `ask` 为空；工具名对照已登记的工具检查，`known`
    /// 是不被要求询问就直接运行的工具（内置工具与宿主自己的工具），`mcp_tools` 是 MCP
    /// 服务器的工具；以及程序选项。
    pub(super) fn validate(&self, known: impl Fn(&str) -> bool, mcp_tools: &[String]) -> Result<()> {
        ensure!(
            !self.approve_all || self.ask.is_empty(),
            "permissions.approveAll asks for no approval, so permissions.ask must be empty"
        );
        let registered = |tool: &str| known(tool) || mcp_tools.iter().any(|name| name == tool);
        for tool in &self.ask {
            ensure!(registered(tool), "permissions.ask: unknown tool {tool:?}");
        }
        for tool in self.allowed_tools() {
            ensure!(
                !known(&tool),
                "permissions.allow: {tool:?} runs without asking unless it is in permissions.ask"
            );
            ensure!(registered(&tool), "permissions.allow: unknown tool {tool:?}");
            ensure!(
                !self.ask.contains(&tool),
                "permissions.allow: {tool:?} is in permissions.ask as well"
            );
        }
        for tool in self.denied_tools() {
            ensure!(registered(&tool), "permissions.deny: unknown tool {tool:?}");
        }
        let commands = self.allowed_commands();
        for (program, options) in &self.allow_options {
            check_program_options(program, options)?;
            // 选项按命令的第一个词查找：对于只允许跟在另一个词（例如 `sudo` 或其目录）
            // 后面出现的程序，这些选项看似有限制，实际什么也限制不了。
            ensure!(
                commands.iter().any(|command| begins_with_program(command, program)),
                "permissions.allowOptions.{program}: no bash(...) entry of permissions.allow begins with {program}, so these options would limit nothing; allow the program's commands by its name"
            );
        }
        Ok(())
    }
}

/// `command` 的第一个词是否为 `program`，不区分大小写，与查找程序选项的方式相同。
fn begins_with_program(command: &str, program: &str) -> bool {
    command
        .split_whitespace()
        .next()
        .is_some_and(|word| word.to_lowercase() == program)
}

fn bash_texts(entries: &[Entry]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            Entry::Bash(text) => Some(text.clone()),
            Entry::Tool(_) => None,
        })
        .collect()
}

fn tool_names(entries: &[Entry]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            Entry::Tool(name) => Some(name.clone()),
            Entry::Bash(_) => None,
        })
        .collect()
}

/// `permissions.allowOptions` 中的程序名是一个词，与命令中的程序一样；且是小写，
/// 因为查找时不区分大小写：`Tool` 与 `tool` 会把同一个程序列两次。它的选项必须是能匹配命令的选项。
fn check_program_options(program: &str, options: &ProgramOptions) -> Result<()> {
    ensure!(
        !program.is_empty() && !program.contains(char::is_whitespace) && program.to_lowercase() == program,
        "permissions.allowOptions: program {program:?} must be one lowercase word"
    );
    options
        .validate()
        .map_err(|error| anyhow::anyhow!("permissions.allowOptions.{program}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Permissions> {
        let raw: RawPermissions = toml::from_str(text)?;
        let mut permissions = Permissions::default();
        raw.apply(&mut permissions)?;
        Ok(permissions)
    }

    fn known(tool: &str) -> bool {
        ["bash", "read_file", "write_file"].contains(&tool)
    }

    #[test]
    fn entries_are_tools_or_bash_texts() {
        let permissions = parse(
            "ask = ['bash']\nallow = ['bash(kubectl get)', 'prom__query']\nallowExcept = ['secret']\n\
             deny = ['bash(rm -rf)', 'write_file']",
        )
        .unwrap();
        assert_eq!(permissions.allowed_commands(), ["kubectl get"]);
        assert_eq!(permissions.allowed_tools(), ["prom__query"]);
        assert_eq!(permissions.denied_commands(), ["rm -rf"]);
        assert_eq!(permissions.denied_tools(), ["write_file"]);
        assert!(permissions.auto_approval().uncovered("kubectl get pods").is_none());
        assert!(permissions.auto_approval().uncovered("kubectl get secret x").is_some());
        permissions.validate(known, &["prom__query".into()]).unwrap();
    }

    #[test]
    fn malformed_entries_name_their_field() {
        for (text, expected) in [
            ("ask = ['bash(ls)']", "permissions.ask: \"bash(ls)\": ask names tools"),
            ("ask = [' ']", "permissions.ask: an entry must not be empty"),
            ("allow = ['bash()']", "permissions.allow: \"bash()\" names no command"),
            (
                "allow = ['bash(  )']",
                "permissions.allow: \"bash(  )\" names no command",
            ),
            (
                "deny = ['bash(rm']",
                "permissions.deny: \"bash(rm\" has no closing parenthesis",
            ),
            (
                "deny = ['shell(rm)']",
                "permissions.deny: \"shell(rm)\" is neither a tool name",
            ),
            ("allow = ['']", "permissions.allow: an entry must not be empty"),
            (
                "allowExcept = [' ']",
                "permissions.allowExcept: an entry must not be empty",
            ),
            ("autoApprove = ['ls']", "unknown field `autoApprove`"),
        ] {
            let error = format!("{:#}", parse(text).unwrap_err());
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    #[test]
    fn tool_names_are_checked_against_the_registered_tools() {
        let mcp = ["prom__query".to_string()];
        for (text, expected) in [
            ("ask = ['missing']", "permissions.ask: unknown tool \"missing\""),
            ("deny = ['missing']", "permissions.deny: unknown tool \"missing\""),
            ("allow = ['missing']", "permissions.allow: unknown tool \"missing\""),
            (
                "allow = ['read_file']",
                "permissions.allow: \"read_file\" runs without asking unless it is in permissions.ask",
            ),
            (
                "ask = ['prom__query']\nallow = ['prom__query']",
                "permissions.allow: \"prom__query\" is in permissions.ask as well",
            ),
        ] {
            let error = format!("{:#}", parse(text).unwrap().validate(known, &mcp).unwrap_err());
            assert!(error.contains(expected), "{text}: {error}");
        }
    }
}
