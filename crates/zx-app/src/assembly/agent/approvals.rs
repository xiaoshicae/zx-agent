//! agent 会话中哪些调用在执行前询问、由谁回答，只决定一次（[`ApprovalPlan::new`]）：agent 的策略、
//! 告知模型的提示词段落与宿主显示的提示都由这一份决定得出，所以它们不会不一致。

use std::sync::Arc;

use zx_core::policy::PolicyDecision;
use zx_core::tools::{Effects, Tool};

use super::Approver;
use crate::assembly::Asking;
use crate::builtin::policy::{Rule, RuleMatcher, RulePolicy};
use crate::builtin::tools::BASH;
use crate::config::{Permissions, lists};

/// 说明哪些调用要询问的提示词段落的名字。
pub(in crate::assembly) const APPROVALS: &str = "approvals";

/// 一次调用为什么要询问，显示给回答审批的人：agent 的 `permissions.ask` 列出了它的工具；
/// 它是 bash 命令，有人回答时总要询问；它的工具来自 MCP 服务器，`permissions.allow` 没有列出。
const LISTED: &str = "the agent requires tool approval";
const COMMAND: &str = "bash commands require approval";
const REMOTE: &str = "this tool requires approval (not in permissions.allow)";

/// bash 命令不经任何人询问就在本机执行时（[`ApprovalPlan::notices`]），宿主告诉用户的话：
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

/// 一个 agent 的审批：权限为 `permissions` 的 agent 的调用中，哪些在执行前询问，由谁回答。
pub(super) struct ApprovalPlan<'a> {
    permissions: &'a Permissions,
    approver: Approver,
    /// agent 是否启用了 bash。
    runs_commands: bool,
    asking: AskingCalls,
}

/// 在执行前询问的调用。
enum AskingCalls {
    /// 都不询问：所有调用都已批准，或由 agent 批准（`permissions.approveAll`，
    /// 因为它的容器就是隔离环境），或由宿主批准（[`Asking::Never`]）。
    Nothing,
    /// 这些工具的调用，每个工具一次，附上询问的理由；自动批准的 bash 命令除外。
    Tools(Vec<(String, &'static str)>),
}

impl AskingCalls {
    /// 权限为 `permissions`、会话可能有工具 `offered`、由 `approver` 回答审批的 agent 的调用中，
    /// 哪些要询问。权限拒绝的工具不问就被拒绝，所以不在其中。
    fn new(approver: Approver, permissions: &Permissions, offered: &Offered<'_>) -> Self {
        let Offered { enabled, session, mcp } = offered;
        let is_offered =
            |name: &str| lists(enabled, name) || lists(session, name) || mcp.iter().any(|tool| tool.name() == name);
        let listed = permissions
            .ask
            .iter()
            .map(String::as_str)
            .filter(|name| is_offered(name));
        let bash = (approver == Approver::Person && lists(enabled, BASH)).then_some(BASH);
        // 受信任、可以声明哪些工具只读的服务器，其只读工具像内置工具一样直接运行；其余服务器的注解只是提示。
        let remote = mcp
            .iter()
            .filter(|tool| tool.effects() != Effects::ReadOnly && !lists(&permissions.allow.tools, tool.name()))
            .map(|tool| tool.name());
        let mut tools: Vec<(String, &'static str)> = Vec::new();
        for (name, reason) in listed
            .map(|name| (name, LISTED))
            .chain(bash.map(|name| (name, COMMAND)))
            .chain(remote.map(|name| (name, REMOTE)))
            .filter(|(name, _)| !lists(&permissions.deny.tools, name))
        {
            if !tools.iter().any(|(asked, _)| asked == name) {
                tools.push((name.to_string(), reason));
            }
        }
        Self::Tools(tools)
    }
}

impl<'a> ApprovalPlan<'a> {
    /// 权限为 `permissions`、会话可能有工具 `offered`、由 `approver` 回答审批的 agent 的审批；
    /// 宿主的设定 `asking` 叠加在其上。
    pub(super) fn new(asking: Asking, approver: Approver, permissions: &'a Permissions, offered: &Offered<'_>) -> Self {
        Self {
            permissions,
            approver,
            runs_commands: lists(offered.enabled, BASH),
            asking: if permissions.approve_all || asking == Asking::Never {
                AskingCalls::Nothing
            } else {
                AskingCalls::new(approver, permissions, offered)
            },
        }
    }

    /// 要询问的工具，附上询问的理由。
    fn tools(&self) -> &[(String, &'static str)] {
        match &self.asking {
            AskingCalls::Nothing => &[],
            AskingCalls::Tools(tools) => tools,
        }
    }

    fn asks(&self, name: &str) -> bool {
        self.tools().iter().any(|(tool, _)| tool == name)
    }

    /// 执行这份决定的策略：拒绝权限所拒绝的工具，询问要询问的，允许其余调用。
    pub(super) fn policy(&self) -> RulePolicy {
        let rule = |tool: &str, decision| Rule {
            matcher: RuleMatcher::Tool(tool.into()),
            decision,
        };
        let denied = self
            .permissions
            .deny
            .tools
            .iter()
            .map(|tool| rule(tool, PolicyDecision::Deny("tool denied by the agent".into())));
        let asking = self
            .tools()
            .iter()
            .map(|(tool, reason)| rule(tool, PolicyDecision::Ask((*reason).into())));
        let others = Rule {
            matcher: RuleMatcher::Any,
            decision: PolicyDecision::Allow,
        };
        RulePolicy::new(denied.chain(asking).chain([others]).collect()).auto_approve(self.permissions.auto_approval())
    }

    /// 自动批准的命令前缀；没有命令要询问时为 `None`，因为所有调用都已批准。
    pub(super) fn auto_approved_commands(&self) -> Option<&'a [String]> {
        match self.asking {
            AskingCalls::Nothing => None,
            AskingCalls::Tools(_) => Some(&self.permissions.allow.commands),
        }
    }

    /// 宿主就这些调用告诉用户一次的话：agent 启用了 bash，权限既不拒绝也不询问 bash 命令，
    /// 且执行环境不隔离命令（`isolates_commands`）时，为 [`UNASKED_COMMANDS`]；否则什么都不说。
    pub(super) fn notices(&self, isolates_commands: bool) -> Vec<String> {
        let unasked = matches!(self.asking, AskingCalls::Tools(_))
            && self.runs_commands
            && !self.asks(BASH)
            && !lists(&self.permissions.deny.tools, BASH);
        if unasked && !isolates_commands {
            vec![UNASKED_COMMANDS.to_string()]
        } else {
            Vec::new()
        }
    }

    /// 告诉模型哪些调用要询问以及它们的结果会怎样的提示词段落；没有工具要询问时为空。
    /// 自动批准的命令只列出前缀，仍会让它们询问的情况只作概括描述：模型需要知道该避开什么，
    /// 不需要知道具体的检查。
    pub(super) fn section(&self) -> String {
        let AskingCalls::Tools(tools) = &self.asking else {
            return NOTHING_ASKS.to_string();
        };
        if tools.is_empty() {
            return String::new();
        }
        let names: Vec<&str> = tools.iter().map(|(name, _)| name.as_str()).collect();
        let names = names.join(", ");
        let mut sentences = vec![match self.approver {
            Approver::Person => format!("A person approves each call of these tools before it runs: {names}."),
            Approver::Nobody => {
                format!("No one answers approvals in this run, so calls of these tools are denied: {names}.")
            }
        }];
        let commands = &self.permissions.allow.commands;
        if self.asks(BASH) && !commands.is_empty() {
            sentences.push(format!(
                "Plain bash commands that start with {} can skip approval, unless they contain quotes, $, wildcards, redirection, chaining or a URL.",
                commands.join(", ")
            ));
        }
        sentences.push("Other tools run without asking, except those the agent's rules deny.".to_string());
        sentences.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use zx_ai::ToolCall;
    use zx_core::tools::{ToolContext, ToolOutput};

    use super::*;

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

        fn description(&self) -> String {
            String::new()
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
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

    /// `permissions.ask` 为 `ask`、自动批准 `commands` 的权限。
    fn permissions(ask: &[&str], commands: &[&str]) -> Permissions {
        let mut permissions = Permissions {
            ask: names(ask),
            ..Permissions::default()
        };
        permissions.allow.commands = names(commands);
        permissions
    }

    /// 权限为 `permissions`、`tools` 为 `enabled`、由 `approver` 回答的 agent 的审批；
    /// 宿主给每个会话 `send_file`，MCP 服务器有工具 `mcp`。
    fn plan<'a>(
        approver: Approver,
        permissions: &'a Permissions,
        enabled: &[&str],
        mcp: &[Arc<dyn Tool>],
    ) -> ApprovalPlan<'a> {
        let offered = Offered {
            enabled: &names(enabled),
            session: &names(&["send_file"]),
            mcp,
        };
        ApprovalPlan::new(Asking::AsConfigured, approver, permissions, &offered)
    }

    #[test]
    fn the_policy_asks_about_the_tools_the_section_names_and_no_others() {
        // write_file 不在任何会话中：既没有启用，宿主也没有给每个会话。
        let permissions = permissions(&["edit_file", "send_file", "write_file"], &[]);
        let plan = plan(Approver::Nobody, &permissions, &["edit_file", "read_file"], &[]);

        let policy = plan.policy();

        assert_eq!(
            plan.section(),
            "No one answers approvals in this run, so calls of these tools are denied: edit_file, send_file. Other tools run without asking, except those the agent's rules deny."
        );
        for (tool, asks) in [
            ("edit_file", true),
            ("send_file", true),
            ("write_file", false),
            ("read_file", false),
        ] {
            let call = ToolCall {
                id: "call".into(),
                name: tool.into(),
                arguments: json!({}),
                arguments_error: None,
            };
            let decision = policy.decision(&call, Path::new("/"));
            assert_eq!(matches!(decision, PolicyDecision::Ask(_)), asks, "{tool}: {decision:?}");
        }
    }

    #[test]
    fn a_person_is_told_which_tools_ask_and_which_commands_may_skip_it() {
        let permissions = permissions(&["bash", "edit_file", "write_file"], &["grep", "head"]);
        let plan = plan(
            Approver::Person,
            &permissions,
            &["bash", "read_file", "edit_file"],
            &prom(),
        );

        assert_eq!(
            plan.section(),
            "A person approves each call of these tools before it runs: bash, edit_file, prom__query. \
             Plain bash commands that start with grep, head can skip approval, unless they contain quotes, $, \
             wildcards, redirection, chaining or a URL. Other tools run without asking, except those the agent's rules deny."
        );
        assert_eq!(plan.auto_approved_commands(), Some(&names(&["grep", "head"])[..]));
    }

    #[test]
    fn without_a_person_the_tools_that_ask_are_denied_and_bash_asks_only_when_listed() {
        let permissions = permissions(&[], &["grep"]);
        let plan = plan(Approver::Nobody, &permissions, &["bash"], &prom());

        assert_eq!(
            plan.section(),
            "No one answers approvals in this run, so calls of these tools are denied: prom__query. Other tools run without asking, except those the agent's rules deny."
        );
    }

    #[test]
    fn a_tool_of_the_agents_list_asks_wherever_a_session_gets_it_and_not_where_none_does() {
        // 分别是：已启用的、宿主给每个会话的、来自受信任服务器且声明只读的，以及任何会话都没有的。
        let permissions = permissions(&["edit_file", "send_file", "prom__status", "write_file"], &[]);
        let plan = plan(Approver::Nobody, &permissions, &["edit_file"], &prom());

        let tools: Vec<&str> = plan.tools().iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(tools, ["edit_file", "send_file", "prom__status", "prom__query"]);
        assert_eq!(
            plan.section(),
            "No one answers approvals in this run, so calls of these tools are denied: edit_file, send_file, \
             prom__status, prom__query. Other tools run without asking, except those the agent's rules deny."
        );
    }

    #[test]
    fn a_tool_the_agent_denies_is_not_said_to_be_approved_by_anyone() {
        let mut permissions = permissions(&["edit_file", "write_file"], &[]);
        permissions.deny.tools = names(&["write_file", "prom__query"]);
        let plan = plan(Approver::Person, &permissions, &["edit_file", "write_file"], &prom());

        let tools: Vec<&str> = plan.tools().iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(tools, ["edit_file"]);
    }

    #[test]
    fn nothing_is_said_when_no_tool_asks() {
        let permissions = permissions(&[], &["grep"]);
        assert_eq!(plan(Approver::Nobody, &permissions, &["bash"], &[]).section(), "");
        // 只有 agent 有 bash 时，bash 才询问人。
        assert_eq!(plan(Approver::Person, &permissions, &["read_file"], &[]).section(), "");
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
        let asking = permissions(&["bash"], &["grep"]);
        for (host, permissions) in [(Asking::AsConfigured, &approving), (Asking::Never, &asking)] {
            for approver in [Approver::Person, Approver::Nobody] {
                let plan = ApprovalPlan::new(host, approver, permissions, &offered);
                assert_eq!(plan.section(), NOTHING_ASKS);
                assert_eq!(plan.tools(), []);
                assert_eq!(plan.auto_approved_commands(), None);
                // 跳过审批另有自己的提示。
                assert!(plan.notices(false).is_empty());
            }
        }
    }

    #[test]
    fn bash_runs_unasked_only_where_nobody_answers_and_nothing_holds_it_back() {
        let told = |approver, permissions: &Permissions, enabled: &[&str], isolates| {
            !plan(approver, permissions, enabled, &[]).notices(isolates).is_empty()
        };
        let open = permissions(&[], &[]);
        let mut denying = permissions(&[], &[]);
        denying.deny.tools = names(&["bash"]);
        assert!(told(Approver::Nobody, &open, &["bash"], false));
        // 有人被询问、bash 没有启用、对它询问或拒绝它、执行环境隔离它：都没有要告诉的。
        assert!(!told(Approver::Person, &open, &["bash"], false));
        assert!(!told(Approver::Nobody, &open, &["read_file"], false));
        assert!(!told(Approver::Nobody, &denying, &["bash"], false));
        assert!(!told(Approver::Nobody, &permissions(&["bash"], &[]), &["bash"], false));
        assert!(!told(Approver::Nobody, &open, &["bash"], true));
    }

    #[test]
    fn bash_asks_a_person_even_where_the_agent_does_not_list_it() {
        let permissions = permissions(&["edit_file"], &[]);
        let plan = plan(Approver::Person, &permissions, &["bash", "edit_file"], &[]);
        assert_eq!(
            plan.tools(),
            [("edit_file".to_string(), LISTED), ("bash".to_string(), COMMAND)]
        );
    }
}
