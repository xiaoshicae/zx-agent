//! 哪些调用在执行前询问，只决定一次（[`Asked::new`]）：agent 的策略对它列出的工具询问，
//! 告知模型的提示词段落也从同样的列表中列出这些工具，所以两者不会不一致。

use std::sync::Arc;

use zx_agent::builtin::tools::BASH;
use zx_agent::tools::{Effects, Tool};

use super::Approvals;
use crate::assembly::Asking;
use crate::assembly::execution::ExecutorFactory;
use crate::config::Permissions;

/// 说明哪些调用要询问的提示词段落的名字。
pub(super) const APPROVALS: &str = "approvals";

/// bash 命令不经任何人询问就在本机执行时（[`Asked::bash_runs_unasked`]），宿主告诉用户的话：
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
    /// 列出的工具的调用。有人回答时，每条 bash 命令也要询问，自动批准的除外。
    Tools {
        /// agent 的 `permissions.ask` 中、其会话可能有的工具。
        agent: Vec<String>,
        /// `permissions.allow` 没有列出的 MCP 服务器工具，受信任的服务器声明只读的除外。
        mcp: Vec<String>,
        /// agent 是否启用了 bash；bash 的命令要询问人。
        bash: bool,
    },
}

impl Asked {
    /// 在权限为 `permissions`、会话可能有工具 `offered` 的 agent 的调用中，哪些要询问；宿主的设定
    /// `asking` 叠加在其上。
    pub(super) fn new(asking: Asking, permissions: &Permissions, offered: &Offered<'_>) -> Self {
        if permissions.approve_all || asking == Asking::Never {
            return Self::Nothing;
        }
        let Offered { enabled, session, mcp } = offered;
        let holds = |names: &[String], name: &str| names.iter().any(|held| held == name);
        let agent = permissions
            .ask
            .iter()
            .filter(|name| {
                holds(enabled, name) || holds(session, name) || mcp.iter().any(|tool| tool.name() == name.as_str())
            })
            .cloned()
            .collect();
        let allowed = permissions.allowed_tools();
        // 受信任、可以声明哪些工具只读的服务器，其只读工具像内置工具一样直接运行。
        let mcp = mcp
            .iter()
            .filter(|tool| tool.effects() != Effects::ReadOnly)
            .map(|tool| tool.name().to_string())
            .filter(|name| !allowed.contains(name))
            .collect();
        Self::Tools {
            agent,
            mcp,
            bash: holds(enabled, BASH),
        }
    }

    /// 宿主就这些调用告诉用户一次的话：在 agent 的 `permissions` 下 bash
    /// 命令会不经任何人询问就执行（[`bash_runs_unasked`](Self::bash_runs_unasked)），且 `executor`
    /// 不隔离命令时，为 [`UNASKED_COMMANDS`]；否则什么都不说。
    pub(super) fn notices(
        &self,
        approvals: Approvals<'_>,
        permissions: &Permissions,
        executor: &dyn ExecutorFactory,
    ) -> Vec<String> {
        if executor.isolates() || !self.bash_runs_unasked(approvals, &permissions.denied_tools()) {
            return Vec::new();
        }
        vec![UNASKED_COMMANDS.to_string()]
    }

    /// 没有跳过审批时，bash 命令是否会不经任何人询问就执行：`approvals` 中没有人回答，agent 启用了
    /// bash，且 agent 的 `permissions.ask` 与被拒绝的工具 `denied` 中都不含它。
    /// 跳过审批时什么都不询问，那种情况另行告知。
    fn bash_runs_unasked(&self, approvals: Approvals<'_>, denied: &[String]) -> bool {
        let Self::Tools { agent, bash, .. } = self else {
            return false;
        };
        let holds_bash = |tools: &[String]| tools.iter().any(|tool| tool == BASH);
        matches!(approvals, Approvals::Nobody) && *bash && !holds_bash(agent) && !holds_bash(denied)
    }

    /// 在 `approvals` 说明由谁回答时，告诉模型哪些调用要询问以及它们的结果会怎样的提示词段落：
    /// 策略要询问的每个工具，以及在有人回答且 agent 启用 bash 时的 bash；没有工具要询问时为空。
    /// 自动批准的 `commands` 只列出前缀，仍会让它们询问的情况只作概括描述：模型需要知道该避开什么，
    /// 不需要知道具体的检查。
    pub(super) fn section(&self, approvals: Approvals<'_>, commands: &[String]) -> String {
        let Self::Tools { agent, mcp, bash } = self else {
            return NOTHING_ASKS.to_string();
        };
        let bash = (*bash && matches!(approvals, Approvals::Person(_))).then_some(BASH);
        let listed = bash
            .into_iter()
            .chain(agent.iter().map(String::as_str))
            .chain(mcp.iter().map(String::as_str));
        let mut tools: Vec<&str> = Vec::new();
        for name in listed {
            if !tools.contains(&name) {
                tools.push(name);
            }
        }
        if tools.is_empty() {
            return String::new();
        }
        let tools_list = tools.join(", ");
        let mut sentences = vec![match approvals {
            Approvals::Person(_) => format!("A person approves each call of these tools before it runs: {tools_list}."),
            Approvals::Nobody => {
                format!("No one answers approvals in this run, so calls of these tools are denied: {tools_list}.")
            }
        }];
        if tools.contains(&BASH) && !commands.is_empty() {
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
    use zx_agent::ai::ToolDef;
    use zx_agent::tools::{ToolContext, ToolOutput};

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

    /// `permissions.ask` 为 `ask`、`tools` 为 `enabled` 的 agent 中哪些要询问；宿主给每个会话
    /// `send_file`，MCP 服务器有工具 `mcp`。
    fn asked(ask: &[&str], enabled: &[&str], mcp: &[Arc<dyn Tool>]) -> Asked {
        let mut permissions = Permissions::default();
        permissions.ask = names(ask);
        let offered = Offered {
            enabled: &names(enabled),
            session: &names(&["send_file"]),
            mcp,
        };
        Asked::new(Asking::AsConfigured, &permissions, &offered)
    }

    #[test]
    fn a_person_is_told_which_tools_ask_and_which_commands_may_skip_it() {
        let asked = asked(
            &["bash", "edit_file", "write_file"],
            &["bash", "read_file", "edit_file"],
            &prom(),
        );

        let section = asked.section(Approvals::Person("ask"), &names(&["grep", "head"]));

        assert_eq!(
            section,
            "A person approves each call of these tools before it runs: bash, edit_file, prom__query. \
             Plain bash commands that start with grep, head can skip approval, unless they contain quotes, $, \
             wildcards, redirection, chaining or a URL. Other tools run without asking."
        );
    }

    #[test]
    fn without_a_person_the_tools_that_ask_are_denied_and_bash_asks_only_when_listed() {
        let asked = asked(&[], &["bash"], &prom());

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
            &["edit_file", "send_file", "prom__status", "write_file"],
            &["edit_file"],
            &prom(),
        );

        let Asked::Tools { agent, mcp, bash } = &asked else {
            panic!("nothing asks");
        };
        assert_eq!(*agent, ["edit_file", "send_file", "prom__status"]);
        assert_eq!(*mcp, ["prom__query"]);
        assert!(!bash);
        assert_eq!(
            asked.section(Approvals::Nobody, &[]),
            "No one answers approvals in this run, so calls of these tools are denied: edit_file, send_file, \
             prom__status, prom__query. Other tools run without asking."
        );
    }

    #[test]
    fn nothing_is_said_when_no_tool_asks() {
        assert_eq!(
            asked(&[], &["bash"], &[]).section(Approvals::Nobody, &names(&["grep"])),
            ""
        );
        // 只有 agent 有 bash 时，bash 才询问人。
        assert_eq!(
            asked(&[], &["read_file"], &[]).section(Approvals::Person("ask"), &[]),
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
        let mut approving = Permissions::default();
        approving.approve_all = true;
        assert!(matches!(
            Asked::new(Asking::AsConfigured, &approving, &offered),
            Asked::Nothing
        ));
        let mut permissions = Permissions::default();
        permissions.ask = names(&["bash"]);
        assert!(matches!(
            Asked::new(Asking::Never, &permissions, &offered),
            Asked::Nothing
        ));
    }

    #[test]
    fn bash_runs_unasked_only_where_nobody_answers_and_nothing_holds_it_back() {
        let none: &[String] = &[];
        let unasked = asked(&[], &["bash"], &[]);
        let bash = names(&["bash"]);
        assert!(unasked.bash_runs_unasked(Approvals::Nobody, none));
        // 有人被询问、bash 没有启用、对它询问或拒绝它：它都不会不经询问就执行。
        assert!(!unasked.bash_runs_unasked(Approvals::Person("ask"), none));
        assert!(!asked(&[], &["read_file"], &[]).bash_runs_unasked(Approvals::Nobody, none));
        assert!(!unasked.bash_runs_unasked(Approvals::Nobody, &bash));
        assert!(!asked(&["bash"], &["bash"], &[]).bash_runs_unasked(Approvals::Nobody, none));
        // 跳过审批另有自己的提示。
        assert!(!Asked::Nothing.bash_runs_unasked(Approvals::Nobody, none));
    }

    #[test]
    fn bash_running_unasked_is_told_only_where_the_executor_does_not_isolate_it() {
        let executors = built_in(&ContainerSettings::default());
        let unasked = asked(&[], &["bash"], &[]);
        let permissions = Permissions::default();
        let notices = |name: &str| {
            let executor = executors.get(name).unwrap().as_ref();
            unasked.notices(Approvals::Nobody, &permissions, executor)
        };
        assert_eq!(notices(LOCAL), [UNASKED_COMMANDS]);
        assert!(notices(CONTAINER).is_empty());
    }

    #[test]
    fn skipped_approvals_are_said_whoever_would_answer() {
        for approvals in [Approvals::Person("ask"), Approvals::Nobody] {
            assert_eq!(Asked::Nothing.section(approvals, &[]), NOTHING_ASKS);
        }
    }
}
