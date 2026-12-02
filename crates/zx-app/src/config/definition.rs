//! An agent: what it does and may do. A host runs one of the built-in agents, which a file of
//! the same name in the `agents/` directory of the zx-agent home replaces, or another file
//! there that it chooses by name.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use zx_agent::agent::RunLimits;
use zx_agent::builtin::tools::{EXECUTOR_TOOL_NAMES, READ_OUTPUT};
use zx_agent::compaction::{self, DEFAULT_RESERVE_TOKENS, TokenTrigger};

use super::agent_file::{AgentFile, compaction_error, settle_token_trigger};
use super::context::ProjectContext;
use super::permissions::Permissions;
use super::skills::{READ_SKILL, Skill, validate_skills};
use super::{Config, read_text};

/// Under the zx-agent home: the user's agents. One of a built-in agent's name replaces it; a
/// host chooses the others by name.
const AGENTS_DIR: &str = "agents";

/// A built-in agent: the one a host runs, unless the user's file of its name replaces it. An
/// agent file may extend one of these, never another file.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Builtin {
    /// A neutral agent for runs that nobody attends: approvals have no one to answer them.
    Unattended,
    /// An agent for a conversation with a person, who answers its approvals.
    Assistant,
}

impl Builtin {
    /// Its name, as `extends` and the user's file in `agents/` spell it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Unattended => "unattended",
            Self::Assistant => "assistant",
        }
    }

    /// The built-in agent `name` names, as [`name`](Self::name) spells it.
    fn named(name: &str) -> Option<Self> {
        [Self::Unattended, Self::Assistant]
            .into_iter()
            .find(|builtin| builtin.name() == name)
    }

    /// The agent file embedded in the program.
    fn source(self) -> &'static str {
        match self {
            Self::Unattended => include_str!("../../agents/unattended.md"),
            Self::Assistant => include_str!("../../agents/assistant.md"),
        }
    }
}

/// The tools a host registers besides the built-in ones, by name, which an agent may name:
/// `own`, which the agent's `tools` enables and which run unless `permissions.ask` names them,
/// as the built-in tools do; and the `session` tools it gives each session of its own,
/// offered in every session, which run unless `permissions.ask` names them.
#[derive(Default)]
pub(crate) struct HostTools {
    pub(crate) own: Vec<String>,
    pub(crate) session: Vec<String>,
}

/// A resolved agent: its file over the built-in agent it extends. The assembly lays what a
/// host says over the agent ([`Overrides`](crate::Overrides)) on it and checks it again.
#[derive(Debug)]
pub(crate) struct AgentDefinition {
    /// The file stem, or the built-in agent's name.
    pub(crate) name: String,
    /// Effective preamble, before generated machine and project sections.
    pub(crate) instructions: String,
    /// The tools the agent enables, by name: built-in ones and the host's own. read_skill is
    /// offered only to an agent with skills, and an agent with skills enables it.
    pub(crate) tools: Vec<String>,
    /// What the agent may do, whatever its instructions say: which tools ask, which calls run
    /// without asking and which are denied.
    pub(crate) permissions: Permissions,
    /// The limits of each run: model requests, time, tokens and cost.
    pub(crate) limits: RunLimits,
    /// Number of length-truncated responses to continue automatically.
    pub(crate) max_continuations: u32,
    /// Project guidance discovery and explicit file paths.
    pub(crate) context: ProjectContext,
    /// Catalog metadata; loading does not decode the skill bodies.
    pub(crate) skills: Vec<Skill>,
    /// Automatic trigger and bounded manual summarization settings. A token trigger that no
    /// file sets follows the context window of the model in use while the byte trigger is on.
    pub(crate) compaction: compaction::Config,
}

impl AgentDefinition {
    /// The agent `name`, checked against `config` and the tools of the `host`: the user's
    /// `agents/<name>.md` in the zx-agent `home` when that file exists, else the built-in
    /// agent of that name. No other file is read.
    ///
    /// Fails on a name of other characters than letters, digits, `-` and `_`, and on a name
    /// that is no built-in agent's and has no file.
    pub(crate) fn load(name: &str, home: Option<&Path>, config: &Config, host: &HostTools) -> Result<Self> {
        // The name becomes a file name in `agents/`, so it can name nothing else.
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

    /// The agent of the file at `path`, over the built-in agent it extends, named after the
    /// file and [`checked`](Self::checked); an error in the file names it.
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
        // A canonical file path always has a parent, but keep this error actionable.
        let parent = path.parent().context("the agent has no parent directory")?;
        file.apply(&mut agent, parent).with_context(invalid)?;
        agent.name = name;
        agent.checked(config, host).with_context(invalid)
    }

    /// The agent once every file of it is applied: its token trigger settled
    /// ([`settle_token_trigger`]) and its settings checked against `config` and the tools of
    /// the `host`. Its skills need read_skill among its tools: without the tool they would
    /// be checked and then left out of every session without a word. Checked here, for the
    /// tools of the files alone: those a host gives in their place for one start may leave
    /// the tool out on purpose.
    fn checked(mut self, config: &Config, host: &HostTools) -> Result<Self> {
        settle_token_trigger(&mut self.compaction);
        self.validate(config, host)?;
        ensure!(
            self.skills.is_empty() || self.tools.iter().any(|tool| tool == READ_SKILL),
            "skills: no skill can be read without {READ_SKILL:?} among tools; add it to tools, or remove [[skills]]"
        );
        Ok(self)
    }

    /// The built-in agent `builtin`, over the empty base.
    fn builtin(builtin: Builtin) -> Result<Self> {
        let file = AgentFile::parse(builtin.source()).context("invalid built-in agent")?;
        ensure!(file.extends().is_none(), "a built-in agent extends another");
        let mut agent = Self::empty();
        file.apply(&mut agent, Path::new("."))?;
        agent.name = builtin.name().to_string();
        Ok(agent)
    }

    /// What an agent file without `extends` goes over: no tools, permissions, skills or
    /// instructions, the kernel's limits and summary settings, and no project context.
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
            // Until a file sets `triggerTokens`, the token trigger follows the context window;
            // `load` settles it once every file is applied.
            compaction: compaction::Config {
                trigger_tokens: Some(TokenTrigger::BelowWindow {
                    reserve_tokens: DEFAULT_RESERVE_TOKENS,
                }),
                ..compaction::Config::default()
            },
        }
    }

    /// Check tool names, permissions and skill registrations without reading skill bodies;
    /// the tools may be the `host`'s own, and permissions may name those and the MCP tools of
    /// `config`. Whether commands run where every call may be approved is the executor's to
    /// say, which the assembly checks.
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

/// Whether `path` exists, as a file, a link or anything else; an error other than its absence
/// stops startup rather than silently leaving a user's agent out.
fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

/// Whether `name` is one of the built-in tools an agent may enable.
pub(crate) fn known_tool(name: &str) -> bool {
    EXECUTOR_TOOL_NAMES.contains(&name) || name == READ_OUTPUT || name == READ_SKILL
}

#[cfg(test)]
mod tests;
