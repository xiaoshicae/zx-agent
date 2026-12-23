//! 哪些调用在执行前询问，只决定一次（[`Asked::new`]）：agent 的策略对它们询问，
//! 告知模型的提示词段落也列出同样的工具，所以两者不会不一致。

use std::sync::Arc;

use zx_core::tools::{Effects, Tool};

use super::Approvals;
use crate::assembly::Asking;
use crate::assembly::execution::ExecutorFactory;
use crate::builtin::tools::BASH;
use crate::config::Permissions;

/// 说明哪些调用要询问的提示词段落的名字。
pub(super) const APPROVALS: &str = "approvals";

/// 一次调用为什么要询问，显示给回答审批的人：agent 的 `permissions.ask` 列出了它的工具；
/// 它是 bash 命令，有人回答时总要询问；它的工具来自 MCP 服务器，`permissions.allow` 没有列出。
const LISTED: &str = "the agent requires tool approval";
const COMMAND: &str = "bash commands require approval";
const REMOTE: &str = "this tool requires approval (not in permissions.allow)";

/// bash 命令不经任何人询问就在本机执行时（[`Asked::notices`]），宿主告诉用户的话：
/// 即跳过审批时的那种暴露，只是仅限 bash；跳过审批另有自己的提示。
const UNASKED_COMMANDS: &str = "[bash] nobody answers approvals: bash commands run on this machine without asking, with this process's permissions; only the agent's deny rules apply, and execution = \"container\" in config.toml isolates them";

/// 没有任何调用要询问时段落的内容。
const NOTHING_ASKS: &str =
    "No tool call asks for approval: every call runs at once, except those the agent's rules deny.";

/// agent 的会话可能有的工具，按名字与来源区分。对其他工具的调用找不到工具，所以不会询问。
pub(super) struct Offered<'a> {
    /// agent 的 `tools` 启用的工具：内置工具与宿主自己的工具。
    pub(super) enabled: &'a [String],
    /// 宿主给每个会话的工具，不论 agent 启用了什么。
    pub(super) session: &'a [String],
    /// MCP 服务器的工具，每个 agent 都提供。
    pub(super) mcp: &'a [Arc<dyn Tool>],
}

/// 在执行前询问的调用。
pub(super) enum Asked {
    /// 都不询问：所有调用都已批准，或由 agent 批准（`permissions.approveAll`，
    /// 因为它的容器就是隔离环境），或由宿主批准（[`Asking::Never`]）。
    Nothing,
    /// 这些工具的调用，每个工具一次，附上询问的理由；自动批准的 bash 命令除外。
    Tools(Vec<(String, &'static str)>),
}

impl Asked {
    /// 在权限为 `permissions`、会话可能有工具 `offered`、由 `approvals` 回答审批的 agent
    /// 的调用中，哪些要询问；宿主的设定 `asking` 叠加在其上。
    pub(super) fn new(asking: Asking, permissions: &Permissions, offered: &Offered<'_>, approvals: Approvals) -> Self {
        if permissions.approve_all || asking == Asking::Never {
            return Self::Nothing;
        }
        let Offered { enabled, session, mcp } = offered;
        let holds = |names: &[String], name: &str| names.iter().any(|held| held == name);
        let listed =
            permissions.ask.iter().map(String::as_str).filter(|name| {
                holds(enabled, name) || holds(session, name) || mcp.iter().any(|tool| tool.name() == *name)
            });
        let bash = (approvals == Approvals::Person && holds(enabled, BASH)).then_some(BASH);
        // 受信任、可以声明哪些工具只读的服务器，其只读工具像内置工具一样直接运行；其余服务器的注解只是提示。
        let remote = mcp
            .iter()
            .filter(|tool| tool.effects() != Effects::ReadOnly && !holds(&permissions.allow.tools, tool.name()))
            .map(|tool| tool.name());
        let mut tools: Vec<(String, &'static str)> = Vec::new();
        for (name, reason) in listed
            .map(|name| (name, LISTED))
            .chain(bash.map(|name| (name, COMMAND)))
            .chain(remote.map(|name| (name, REMOTE)))
        {
            if !tools.iter().any(|(asked, _)| asked == name) {
                tools.push((name.to_string(), reason));
            }
        }
        Self::Tools(tools)
    }

    /// 要询问的工具，附上询问的理由。
    pub(super) fn tools(&self) -> &[(String, &'static str)] {
        match self {
            Self::Nothing => &[],
            Self::Tools(tools) => tools,
        }
    }

    fn asks(&self, name: &str) -> bool {
        self.tools().iter().any(|(tool, _)| tool == name)
    }

    /// 宿主就这些调用告诉用户一次的话：agent 的工具 `enabled` 中有 bash，它的 `permissions`
    /// 既不拒绝也不询问 bash 命令，且 `executor` 不隔离命令时，为 [`UNASKED_COMMANDS`]；否则什么都不说。
    pub(super) fn notices(
        &self,
        enabled: &[String],
        permissions: &Permissions,
        executor: &dyn ExecutorFactory,
    ) -> Vec<String> {
        let holds_bash = |tools: &[String]| tools.iter().any(|tool| tool == BASH);
        let unasked = matches!(self, Self::Tools(_))
            && holds_bash(enabled)
            && !self.asks(BASH)
            && !holds_bash(&permissions.deny.tools);
        if unasked && !executor.isolates() {
            vec![UNASKED_COMMANDS.to_string()]
        } else {
            Vec::new()
        }
    }

    /// 在 `approvals` 说明由谁回答时，告诉模型哪些调用要询问以及它们的结果会怎样的提示词段落；
    /// 没有工具要询问时为空。
    /// 自动批准的 `commands` 只列出前缀，仍会让它们询问的情况只作概括描述：模型需要知道该避开什么，
    /// 不需要知道具体的检查。
    pub(super) fn section(&self, approvals: Approvals, commands: &[String]) -> String {
        let Self::Tools(tools) = self else {
            return NOTHING_ASKS.to_string();
        };
        if tools.is_empty() {
            return String::new();
        }
        let names: Vec<&str> = tools.iter().map(|(name, _)| name.as_str()).collect();
        let names = names.join(", ");
        let mut sentences = vec![match approvals {
            Approvals::Person => format!("A person approves each call of these tools before it runs: {names}."),
            Approvals::Nobody => {
                format!("No one answers approvals in this run, so calls of these tools are denied: {names}.")
            }
        }];
        if self.asks(BASH) && !commands.is_empty() {
            sentences.push(format!(
                "Plain bash commands that start with {} can skip approval, unless they contain quotes, $, wildcards, redirection, chaining or a URL.",
                commands.join(", ")
            ));
        }
        sentences.push("Other tools run without asking.".to_string());
        sentences.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use zx_ai::ToolDef;
    use zx_core::tools::{ToolContext, ToolOutput};

    use super::*;
    use crate::assembly::execution::built_in;
    use crate::config::{CONTAINER, ContainerSettings, LOCAL};

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    /// 就询问而言的一个 MCP 服务器工具：它的名字，以及它的调用能改动什么。
    struct Remote(&'static str, Effects);

    #[async_trait]
    impl Tool for Remote {
        fn name(&self) -> &str {
            self.0
        }

        fn definition(&self) -> ToolDef {
            ToolDef {
                name: self.0.into(),
                description: String::new(),
                parameters: json!({"type": "object"}),
            }
        }

        fn effects(&self) -> Effects {
            self.1
        }

        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
            Err("never called".into())
        }
    }

    /// 一个 MCP 服务器的工具：`prom__query` 可能改变状态，`prom__status`
    /// 由受信任的服务器声明为只读。
    fn prom() -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(Remote("prom__query", Effects::SideEffects)),
            Arc::new(Remote("prom__status", Effects::ReadOnly)),
        ]
    }

    /// `permissions.ask` 为 `ask`、`tools` 为 `enabled`、由 `approvals` 回答的 agent 中哪些要询问；
    /// 宿主给每个会话 `send_file`，MCP 服务器有工具 `mcp`。
    fn asked(approvals: Approvals, ask: &[&str], enabled: &[&str], mcp: &[Arc<dyn Tool>]) -> Asked {
        let permissions = Permissions {
            ask: names(ask),
            ..Permissions::default()
        };
        let offered = Offered {
            enabled: &names(enabled),
            session: &names(&["send_file"]),
            mcp,
        };
        Asked::new(Asking::AsConfigured, &permissions, &offered, approvals)
    }

    #[test]
    fn a_person_is_told_which_tools_ask_and_which_commands_may_skip_it() {
        let asked = asked(
            Approvals::Person,
            &["bash", "edit_file", "write_file"],
            &["bash", "read_file", "edit_file"],
            &prom(),
        );

        let section = asked.section(Approvals::Person, &names(&["grep", "head"]));

        assert_eq!(
            section,
            "A person approves each call of these tools before it runs: bash, edit_file, prom__query. \
             Plain bash commands that start with grep, head can skip approval, unless they contain quotes, $, \
             wildcards, redirection, chaining or a URL. Other tools run without asking."
        );
    }

    #[test]
    fn without_a_person_the_tools_that_ask_are_denied_and_bash_asks_only_when_listed() {
        let asked = asked(Approvals::Nobody, &[], &["bash"], &prom());

        let section = asked.section(Approvals::Nobody, &names(&["grep"]));

        assert_eq!(
            section,
            "No one answers approvals in this run, so calls of these tools are denied: prom__query. Other tools run without asking."
        );
    }

    #[test]
    fn a_tool_of_the_agents_list_asks_wherever_a_session_gets_it_and_not_where_none_does() {
        // 分别是：已启用的、宿主给每个会话的、来自受信任服务器且声明只读的，以及任何会话都没有的。
        let asked = asked(
            Approvals::Nobody,
            &["edit_file", "send_file", "prom__status", "write_file"],
            &["edit_file"],
            &prom(),
        );

        let tools: Vec<&str> = asked.tools().iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(tools, ["edit_file", "send_file", "prom__status", "prom__query"]);
        assert_eq!(
            asked.section(Approvals::Nobody, &[]),
            "No one answers approvals in this run, so calls of these tools are denied: edit_file, send_file, \
             prom__status, prom__query. Other tools run without asking."
        );
    }

    #[test]
    fn nothing_is_said_when_no_tool_asks() {
        assert_eq!(
            asked(Approvals::Nobody, &[], &["bash"], &[]).section(Approvals::Nobody, &names(&["grep"])),
            ""
        );
        // 只有 agent 有 bash 时，bash 才询问人。
        assert_eq!(
            asked(Approvals::Person, &[], &["read_file"], &[]).section(Approvals::Person, &[]),
            ""
        );
    }

    #[test]
    fn nothing_asks_where_the_agent_approves_every_call_or_the_host_skips_approvals() {
        let offered = Offered {
            enabled: &names(&["bash"]),
            session: &[],
            mcp: &prom(),
        };
        let approving = Permissions {
            approve_all: true,
            ..Permissions::default()
        };
        assert!(matches!(
            Asked::new(Asking::AsConfigured, &approving, &offered, Approvals::Person),
            Asked::Nothing
        ));
        let permissions = Permissions {
            ask: names(&["bash"]),
            ..Permissions::default()
        };
        assert!(matches!(
            Asked::new(Asking::Never, &permissions, &offered, Approvals::Person),
            Asked::Nothing
        ));
    }

    #[test]
    fn bash_runs_unasked_only_where_nobody_answers_and_nothing_holds_it_back() {
        let executors = built_in(&ContainerSettings::default());
        let bash = names(&["bash"]);
        let told = |asked: &Asked, enabled: &[String], denied: &[String], executor: &str| {
            let mut permissions = Permissions::default();
            permissions.deny.tools = denied.to_vec();
            let executor = executors.get(executor).unwrap().as_ref();
            !asked.notices(enabled, &permissions, executor).is_empty()
        };
        let unasked = asked(Approvals::Nobody, &[], &["bash"], &[]);
        assert!(told(&unasked, &bash, &[], LOCAL));
        // 有人被询问、bash 没有启用、对它询问或拒绝它、执行环境隔离它：都没有要告诉的。
        assert!(!told(&asked(Approvals::Person, &[], &["bash"], &[]), &bash, &[], LOCAL));
        assert!(!told(&unasked, &names(&["read_file"]), &[], LOCAL));
        assert!(!told(&unasked, &bash, &bash, LOCAL));
        assert!(!told(
            &asked(Approvals::Nobody, &["bash"], &["bash"], &[]),
            &bash,
            &[],
            LOCAL
        ));
        assert!(!told(&unasked, &bash, &[], CONTAINER));
        // 跳过审批另有自己的提示。
        assert!(!told(&Asked::Nothing, &bash, &[], LOCAL));
    }

    #[test]
    fn bash_asks_a_person_even_where_the_agent_does_not_list_it() {
        let asked = asked(Approvals::Person, &["edit_file"], &["bash", "edit_file"], &[]);
        assert_eq!(
            asked.tools(),
            [("edit_file".to_string(), LISTED), ("bash".to_string(), COMMAND)]
        );
    }

    #[test]
    fn skipped_approvals_are_said_whoever_would_answer() {
        for approvals in [Approvals::Person, Approvals::Nobody] {
            assert_eq!(Asked::Nothing.section(approvals, &[]), NOTHING_ASKS);
        }
    }
}
