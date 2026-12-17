//! agent：它做什么、可以做什么。宿主运行某个内置 agent（zx-agent 主目录的 `agents/`
//! 目录中的同名文件会替换它），或运行那里由它按名字选择的另一个文件。

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use zx_core::agent::RunLimits;
use zx_core::compaction;
use zx_core::compaction::{DEFAULT_RESERVE_TOKENS, TokenTrigger};

use super::agent_file::{AgentFile, compaction_error, settle_token_trigger};
use super::context::ProjectContext;
use super::permissions::Permissions;
use super::skills::{READ_SKILL, Skill, validate_skills};
use super::{Config, read_text};
use crate::builtin::tools::{EXECUTOR_TOOL_NAMES, READ_OUTPUT};

/// 在 zx-agent 主目录下：用户的 agent。与内置 agent 同名的文件替换该内置 agent；
/// 其他的由宿主按名字选择。
const AGENTS_DIR: &str = "agents";

/// 内置 agent：宿主运行的 agent，除非用户的同名文件替换了它。agent 文件可以扩展其中之一，
/// 但不能扩展另一个文件。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Builtin {
    /// 用于无人值守运行的中性 agent：没有人回答审批。
    Unattended,
    /// 用于与人对话的 agent，由这个人回答它的审批。
    Assistant,
}

impl Builtin {
    /// 它的名字，与 `extends` 及 `agents/` 中用户文件的写法相同。
    pub fn name(self) -> &'static str {
        match self {
            Self::Unattended => "unattended",
            Self::Assistant => "assistant",
        }
    }

    /// `name` 所指的内置 agent，名字的写法与 [`name`](Self::name) 相同。
    fn named(name: &str) -> Option<Self> {
        [Self::Unattended, Self::Assistant]
            .into_iter()
            .find(|builtin| builtin.name() == name)
    }

    /// 嵌入程序中的 agent 文件。
    fn source(self) -> &'static str {
        match self {
            Self::Unattended => include_str!("../../agents/unattended.md"),
            Self::Assistant => include_str!("../../agents/assistant.md"),
        }
    }
}

/// 宿主在内置工具之外登记的工具，按名字，agent 可以列出它们：`own` 由 agent 的 `tools` 启用，
/// 与内置工具一样，除非 `permissions.ask` 列出，否则直接运行；`session`
/// 是宿主给每个会话单独的工具，在每个会话中都提供，除非 `permissions.ask` 列出，否则直接运行。
#[derive(Default)]
pub(crate) struct HostTools {
    pub(crate) own: Vec<String>,
    pub(crate) session: Vec<String>,
}

/// 解析好的 agent：它的文件叠加在所扩展的内置 agent 之上。
/// 装配再在其上叠加宿主的设定（[`Overrides`](crate::Overrides)），并再次检查。
#[derive(Debug)]
pub(crate) struct AgentDefinition {
    /// 文件名（不含扩展名），或内置 agent 的名字。
    pub(crate) name: String,
    /// 生效的开头说明，排在生成的机器与项目段落之前。
    pub(crate) instructions: String,
    /// agent 启用的工具，按名字：内置工具与宿主自己的工具。read_skill 只提供给有 skills 的 agent，
    /// 有 skills 的 agent 会启用它。
    pub(crate) tools: Vec<String>,
    /// agent 可以做什么，不受其说明左右：哪些工具要询问，哪些调用不经询问就执行，哪些被拒绝。
    pub(crate) permissions: Permissions,
    /// 每次运行的上限：模型请求、时间、token 与花费。
    pub(crate) limits: RunLimits,
    /// 因长度截断而自动续写的回复数。
    pub(crate) max_continuations: u32,
    /// 项目指引的发现方式与显式给出的文件路径。
    pub(crate) context: ProjectContext,
    /// 目录元数据；加载时不解码 skill 正文。
    pub(crate) skills: Vec<Skill>,
    /// 自动触发与有界的手动摘要设置。没有文件设置的 token 触发，
    /// 在字节触发开启时跟随所用模型的上下文窗口。
    pub(crate) compaction: compaction::Config,
}

impl AgentDefinition {
    /// 名为 `name` 的 agent，对照 `config` 与 `host` 的工具检查：zx-agent 主目录 `home`
    /// 中存在用户的 `agents/<name>.md` 时用它，否则用同名的内置 agent。不读取其他文件。
    ///
    /// 名字含字母、数字、`-` 与 `_` 以外的字符时失败；名字既不是内置 agent
    /// 的名字也没有对应的文件时失败。
    pub(crate) fn load(name: &str, home: Option<&Path>, config: &Config, host: &HostTools) -> Result<Self> {
        // 名字会成为 `agents/` 中的文件名，所以它不能指向别处。
        let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        ensure!(valid, "agent {name:?}: a name is made of letters, digits, '-' and '_'");
        let path = home.map(|home| home.join(AGENTS_DIR).join(format!("{name}.md")));
        if let Some(path) = &path
            && exists(path)?
        {
            return Self::from_file(path, config, host);
        }
        match (Builtin::named(name), path) {
            (Some(builtin), _) => Self::builtin(builtin)?.checked(config, host),
            (None, Some(path)) => bail!("agent {name:?}: {} does not exist", path.display()),
            (None, None) => bail!("agent {name:?}: there is no zx-agent home to read agents/{name}.md from"),
        }
    }

    /// `path` 处文件定义的 agent，叠加在它所扩展的内置 agent 之上，以文件命名，并经过
    /// [`checked`](Self::checked) 检查；文件中的错误会写明文件。
    fn from_file(path: &Path, config: &Config, host: &HostTools) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot locate agent {}", path.display()))?;
        let invalid = || format!("invalid agent {}", path.display());
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .with_context(|| format!("agent {} has no name", path.display()))?
            .to_string();
        let file = AgentFile::parse(&read_text(&path)?).with_context(invalid)?;
        let mut agent = match file.extends() {
            Some(builtin) => Self::builtin(builtin)?,
            None => {
                ensure!(
                    file.has_instructions(),
                    "agent {} has no instructions: write them below the front matter or extend a built-in agent",
                    path.display()
                );
                Self::empty()
            }
        };
        // 规范化的文件路径总有上级目录，但万一没有，这个错误也要能让人据以处理。
        let parent = path.parent().context("the agent has no parent directory")?;
        file.apply(&mut agent, parent).with_context(invalid)?;
        agent.name = name;
        agent.checked(config, host).with_context(invalid)
    }

    /// agent 的所有文件都应用之后的 agent：确定其 token 触发（[`settle_token_trigger`]），并对照
    /// `config` 与 `host` 的工具检查其设置。它的 skills 要求工具中有 read_skill：没有这个工具，
    /// skills 会通过检查，然后悄无声息地被排除在每个会话之外。这里只针对文件中的工具检查：
    /// 宿主为某次启动代替给出的工具可能有意不含它。
    fn checked(mut self, config: &Config, host: &HostTools) -> Result<Self> {
        settle_token_trigger(&mut self.compaction);
        self.validate(config, host)?;
        ensure!(
            self.skills.is_empty() || self.tools.iter().any(|tool| tool == READ_SKILL),
            "skills: no skill can be read without {READ_SKILL:?} among tools; add it to tools, or remove [[skills]]"
        );
        Ok(self)
    }

    /// 叠加在空基础之上的内置 agent `builtin`。
    fn builtin(builtin: Builtin) -> Result<Self> {
        let file = AgentFile::parse(builtin.source()).context("invalid built-in agent")?;
        ensure!(file.extends().is_none(), "a built-in agent extends another");
        let mut agent = Self::empty();
        file.apply(&mut agent, Path::new("."))?;
        agent.name = builtin.name().to_string();
        Ok(agent)
    }

    /// 没有 `extends` 的 agent 文件所叠加的基础：没有工具、权限、skills 与说明，
    /// 使用内核的上限与摘要设置，没有项目上下文。
    fn empty() -> Self {
        Self {
            name: String::new(),
            instructions: String::new(),
            tools: Vec::new(),
            permissions: Permissions::default(),
            limits: RunLimits::default(),
            max_continuations: 0,
            context: ProjectContext {
                discover: false,
                files: Vec::new(),
            },
            skills: Vec::new(),
            // 在某个文件设置 `triggerTokens` 之前，token 触发跟随上下文窗口；`load`
            // 在所有文件都应用之后确定它。
            compaction: compaction::Config {
                trigger_tokens: Some(TokenTrigger::BelowWindow {
                    reserve_tokens: DEFAULT_RESERVE_TOKENS,
                }),
                ..compaction::Config::default()
            },
        }
    }

    /// 检查工具名、权限与 skill 登记，不读取 skill 正文；工具可以是 `host` 自己的，
    /// 权限可以列出这些工具与 `config` 的 MCP 工具。命令是否在可以批准所有调用的地方执行，
    /// 由执行环境说明，装配会检查这一点。
    pub(crate) fn validate(&self, config: &Config, host: &HostTools) -> Result<()> {
        let known = |name: &str| known_tool(name) || host.own.iter().any(|own| own == name);
        let session = |name: &str| host.session.iter().any(|session| session == name);
        for name in &self.tools {
            ensure!(
                !session(name),
                "tools: the host offers {name:?} in every session; it is not enabled here"
            );
            ensure!(known(name), "tools: unknown tool {name:?}");
        }
        let mcp_tools = config.mcp_tool_names()?;
        self.permissions
            .validate(|name| known(name) || session(name), &mcp_tools)?;
        self.compaction.validate().map_err(|error| compaction_error(&error))?;
        validate_skills(&self.skills)
    }
}

/// `path` 是否存在，不论是文件、链接还是其他东西；不存在以外的错误会让启动停止，
/// 而不是悄无声息地漏掉用户的 agent。
fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

/// `name` 是否是 agent 可以启用的内置工具之一。
pub(crate) fn known_tool(name: &str) -> bool {
    EXECUTOR_TOOL_NAMES.contains(&name) || name == READ_OUTPUT || name == READ_SKILL
}

#[cfg(test)]
mod tests;
