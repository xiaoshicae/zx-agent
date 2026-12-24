//! 按工具名的规则，以及自动批准列表：对列表涵盖的调用，规则的 Ask 变为 Allow。

use std::path::Path;

use async_trait::async_trait;
use zx_core::RunContext;
use zx_core::policy::{PolicyDecision, ToolPolicy};

use super::auto_approve::AutoApprove;
use super::{BashCall, bash_call};
use crate::builtin::ai::ToolCall;

/// 规则匹配的调用。区分 bash 命令靠 [`AutoApprove`]，不靠规则。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleMatcher {
    Any,
    Tool(String),
}

/// 一条规则：它匹配的调用，以及对这些调用的决定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// 规则适用的调用。
    pub matcher: RuleMatcher,
    /// 对匹配的调用的决定。
    pub decision: PolicyDecision,
}

impl Rule {
    fn matches(&self, tool: &str) -> bool {
        match &self.matcher {
            RuleMatcher::Any => true,
            RuleMatcher::Tool(name) => name == tool,
        }
    }
}

/// Deny 规则先于 Ask 尝试，然后是 Allow；同类规则按注册顺序。没有规则匹配的调用被拒绝。有
/// [`AutoApprove`] 列表时，对列表涵盖的 bash 命令的 Ask 决定变为 Allow，
/// 对未涵盖的命令则说明原因（[`AutoApprove::uncovered`]）；Deny 决定从不改变。
pub struct RulePolicy {
    rules: Vec<Rule>,
    auto_approve: AutoApprove,
}

impl RulePolicy {
    /// 只由 `rules` 构成、不自动批准任何调用的策略。
    pub fn new(rules: Vec<Rule>) -> Self {
        Self {
            rules,
            auto_approve: AutoApprove::default(),
        }
    }

    /// 在这个策略的规则会询问时，让 `list` 涵盖的调用直接运行。
    pub fn auto_approve(mut self, list: AutoApprove) -> Self {
        self.auto_approve = list;
        self
    }

    /// 优先级最高的那类规则中第一条匹配的：Deny 先于 Ask，Ask 先于 Allow。
    fn rule_decision(&self, tool_name: &str) -> PolicyDecision {
        let rank = |decision: &PolicyDecision| match decision {
            PolicyDecision::Deny(_) => 0,
            PolicyDecision::Ask(_) => 1,
            PolicyDecision::Allow => 2,
        };
        self.rules
            .iter()
            .filter(|rule| rule.matches(tool_name))
            .min_by_key(|rule| rank(&rule.decision))
            .map_or_else(
                || PolicyDecision::Deny(format!("no policy rule permits {tool_name:?}")),
                |rule| rule.decision.clone(),
            )
    }

    /// 在工作目录 `cwd` 中对 `call` 的决定：取匹配其工具的最严规则；若是询问，而 bash
    /// 命令被自动批准列表涵盖，则改为允许。
    pub fn decision(&self, call: &ToolCall, cwd: &Path) -> PolicyDecision {
        match self.rule_decision(&call.name) {
            PolicyDecision::Ask(reason) => self.unless_auto_approved(call, cwd, reason),
            decision @ (PolicyDecision::Allow | PolicyDecision::Deny(_)) => decision,
        }
    }

    /// 以 `reason` 询问 `call`；若 `call` 运行的 bash 命令（不计开头进入 `cwd` 的 `cd`）
    /// 被自动批准列表涵盖，则允许。列表列出了命令但不含这一条时，
    /// 原因后面再说明是什么让命令仍需询问，供审批的人参考。
    fn unless_auto_approved(&self, call: &ToolCall, cwd: &Path, reason: String) -> PolicyDecision {
        let BashCall::Command(command) = bash_call(call) else {
            return PolicyDecision::Ask(reason);
        };
        match self.auto_approve.uncovered(without_cd_into(command, cwd)) {
            None => PolicyDecision::Allow,
            // 没有列出任何命令，就没有命令预期能不经询问运行。
            Some(_) if self.auto_approve.is_empty() => PolicyDecision::Ask(reason),
            Some(uncovered) => PolicyDecision::Ask(format!("{reason}; not auto-approved: {uncovered}")),
        }
    }
}

#[async_trait]
impl ToolPolicy for RulePolicy {
    async fn check(&self, call: &ToolCall, ctx: &RunContext) -> PolicyDecision {
        self.decision(call, &ctx.cwd)
    }
}

/// 去掉开头进入 `cwd` 的 `cd` 及其后的 `&&` 之后的 `command`，例如在 `/repo` 中运行的
/// `cd /repo && grep x`：命令本来就在 `cwd` 中运行，那个 `cd` 不改变任何东西，而模型常常照样写上。
/// 目录必须是 `.`，或用 shell 原样接受的字符写出 `cwd`；否则原样返回整条 `command`。
fn without_cd_into<'a>(command: &'a str, cwd: &Path) -> &'a str {
    let Some(rest) = command.trim_start().strip_prefix("cd ") else {
        return command;
    };
    let Some((directory, rest)) = rest.trim_start().split_once(char::is_whitespace) else {
        return command;
    };
    let Some(rest) = rest.trim_start().strip_prefix("&&") else {
        return command;
    };
    let literal = directory
        .chars()
        .all(|c| c.is_alphanumeric() || LITERAL_PATH_PUNCTUATION.contains(&c));
    if literal && (directory == "." || Path::new(directory) == cwd) {
        rest.trim_start()
    } else {
        command
    }
}

/// 除字母与数字外，shell 在词中原样保留的路径标点。`~`、`$`、`*`、引号、`\`
/// 等可能让这个词指向另一个目录。
const LITERAL_PATH_PUNCTUATION: &[char] = &['-', '_', '.', '/', ':', '@', '+', ',', '='];

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::builtin::policy::test_support::{call, denied};

    const CWD: &str = "/work/repo";

    fn decide(policy: &RulePolicy, call: &ToolCall) -> PolicyDecision {
        policy.decision(call, Path::new(CWD))
    }

    #[test]
    fn rule_priority_is_deny_then_ask_then_allow_regardless_of_registration() {
        let policy = RulePolicy::new(vec![
            Rule {
                matcher: RuleMatcher::Any,
                decision: PolicyDecision::Allow,
            },
            Rule {
                matcher: RuleMatcher::Tool("bash".into()),
                decision: PolicyDecision::Ask("first ask".into()),
            },
            Rule {
                matcher: RuleMatcher::Any,
                decision: PolicyDecision::Ask("second ask".into()),
            },
            Rule {
                matcher: RuleMatcher::Tool("bash".into()),
                decision: PolicyDecision::Deny("first deny".into()),
            },
            Rule {
                matcher: RuleMatcher::Tool("bash".into()),
                decision: PolicyDecision::Deny("second deny".into()),
            },
        ]);
        assert_eq!(
            decide(&policy, &call("bash", json!({"command": "rm x"}))),
            PolicyDecision::Deny("first deny".into())
        );
        assert_eq!(
            decide(&policy, &call("read_file", json!({}))),
            PolicyDecision::Ask("second ask".into())
        );
        let policy = RulePolicy::new(vec![
            Rule {
                matcher: RuleMatcher::Any,
                decision: PolicyDecision::Allow,
            },
            Rule {
                matcher: RuleMatcher::Tool("bash".into()),
                decision: PolicyDecision::Ask("first".into()),
            },
            Rule {
                matcher: RuleMatcher::Any,
                decision: PolicyDecision::Ask("second".into()),
            },
        ]);
        assert_eq!(
            decide(&policy, &call("bash", json!({}))),
            PolicyDecision::Ask("first".into())
        );
    }

    #[test]
    fn unmatched_calls_fail_closed() {
        let policy = RulePolicy::new(vec![Rule {
            matcher: RuleMatcher::Tool("read_file".into()),
            decision: PolicyDecision::Allow,
        }]);
        assert!(denied(&decide(&policy, &call("bash", json!({"command": "ls"})))));
        assert_eq!(decide(&policy, &call("read_file", json!({}))), PolicyDecision::Allow);
    }

    #[test]
    fn auto_approval_turns_only_a_bash_ask_into_allow() {
        let policy = RulePolicy::new(vec![
            Rule {
                matcher: RuleMatcher::Tool("bash".into()),
                decision: PolicyDecision::Ask("approve bash".into()),
            },
            Rule {
                matcher: RuleMatcher::Any,
                decision: PolicyDecision::Ask("approve any".into()),
            },
        ])
        .auto_approve(AutoApprove::new(["ls"]));
        assert_eq!(
            decide(&policy, &call("bash", json!({"command": "ls -a"}))),
            PolicyDecision::Allow
        );
        assert_eq!(
            decide(&policy, &call("bash", json!({"command": "rm x"}))),
            PolicyDecision::Ask(
                "approve bash; not auto-approved: \"rm x\" starts with none of the auto-approved commands".into()
            )
        );
        assert_eq!(
            decide(&policy, &call("bash", json!({}))),
            PolicyDecision::Ask("approve bash".into())
        );
        assert_eq!(
            decide(&policy, &call("read_file", json!({"command": "ls"}))),
            PolicyDecision::Ask("approve any".into())
        );
    }

    #[test]
    fn an_ask_says_what_keeps_a_command_asking_only_where_commands_are_auto_approved() {
        let asking = |list: AutoApprove| {
            RulePolicy::new(vec![Rule {
                matcher: RuleMatcher::Tool("bash".into()),
                decision: PolicyDecision::Ask("approve bash".into()),
            }])
            .auto_approve(list)
        };
        let quoted = call("bash", json!({"command": "ls 'a b'"}));
        assert_eq!(
            asking(AutoApprove::new(["ls"])).decision(&quoted, Path::new(CWD)),
            PolicyDecision::Ask(
                "approve bash; not auto-approved: it contains '\\'', which can change what the shell runs".into()
            )
        );
        assert_eq!(
            asking(AutoApprove::default()).decision(&quoted, Path::new(CWD)),
            PolicyDecision::Ask("approve bash".into())
        );
    }

    #[test]
    fn auto_approval_never_overrides_a_denial() {
        let list = AutoApprove::new(["ls"]);
        let ls = call("bash", json!({"command": "ls -a"}));
        let denied_by_rule = RulePolicy::new(vec![Rule {
            matcher: RuleMatcher::Tool("bash".into()),
            decision: PolicyDecision::Deny("denied".into()),
        }])
        .auto_approve(list.clone());
        assert_eq!(
            denied_by_rule.decision(&ls, Path::new(CWD)),
            PolicyDecision::Deny("denied".into())
        );
        let unmatched = RulePolicy::new(Vec::new()).auto_approve(list);
        assert!(denied(&unmatched.decision(&ls, Path::new(CWD))));
    }

    #[test]
    fn a_leading_cd_into_the_working_directory_does_not_keep_a_command_asking() {
        let policy = RulePolicy::new(vec![Rule {
            matcher: RuleMatcher::Tool("bash".into()),
            decision: PolicyDecision::Ask("approve bash".into()),
        }])
        .auto_approve(AutoApprove::new(["grep"]));
        let bash = |command: &str| decide(&policy, &call("bash", json!({ "command": command })));
        for command in [
            "cd /work/repo && grep -n x src",
            "cd /work/repo/ &&grep x",
            " cd . &&  grep x",
        ] {
            assert_eq!(bash(command), PolicyDecision::Allow, "{command}");
        }
        // 另一个目录、shell 可能改写的目录、cd 之后的第二条命令或什么都没有：命令照旧需要询问。
        for command in [
            "cd /work && grep x",
            "cd /work/repo/sub && grep x",
            "cd ~/repo && grep x",
            "cd $HOME && grep x",
            "cd /work/repo; grep x",
            "cd /work/repo && grep x && rm y",
            "cd /work/repo && rm y",
            "cd /work/repo &&",
            "cd /work/repo",
        ] {
            assert!(matches!(bash(command), PolicyDecision::Ask(_)), "{command}");
        }
    }
}
