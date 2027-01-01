//! 内置的工具调用策略，每个都是 [`ToolPolicy`](zx_core::policy::ToolPolicy)：按工具的规则，以及
//! `bash` 工具的命令策略；另有 [`AutoApprove`]，即 [`RulePolicy`] 的规则要询问时可以直接运行的 bash
//! 命令。
//!
//! - `rules`：按工具名的规则
//! - `command`：`bash` 的命令策略：拒绝的模式与程序
//! - `auto_approve`：在规则会询问时不经询问即可运行的 bash 命令，以及其他命令要询问的原因
//! - `test_support`，只在测试时编译：策略的测试所检查的调用

mod auto_approve;
mod command;
mod rules;
#[cfg(test)]
mod test_support;

use serde_json::Value;
use zx_ai::ToolCall;

pub use self::auto_approve::{AutoApprove, ProgramOptions};
pub(crate) use self::command::runs_indirectly;
pub use self::command::{
    CommandPolicy, DEFAULT_DATA_ARGUMENT_PROGRAMS, DEFAULT_DENIED_PATTERNS, DEFAULT_DENIED_PROGRAMS,
};
pub use self::rules::{Rule, RuleMatcher, RulePolicy};
use crate::builtin::tools::BASH;

/// 读取 bash 命令的策略眼中的工具调用。
enum BashCall<'a> {
    /// 对其他工具的调用。
    Other,
    /// 对 bash 的调用，其 `command` 参数缺失或不是字符串。
    NoCommand,
    /// 对 bash 的调用，带着它的命令。
    Command(&'a str),
}

/// 在读取 bash 命令的策略看来 `call` 是什么：是否调用 bash，以及用什么命令。
fn bash_call(call: &ToolCall) -> BashCall<'_> {
    if call.name != BASH {
        return BashCall::Other;
    }
    match call.arguments.get("command").and_then(Value::as_str) {
        Some(command) => BashCall::Command(command),
        None => BashCall::NoCommand,
    }
}

/// 把每段连续空白换成一个空格、去掉首尾空白后的 `text`。
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 按拒绝命令或让命令仍需询问的文本的比较方式处理后的 `text`：合并空白并转为小写。
/// 在这里忽略大小写只会多拦下一些命令；允许命令运行的文本则按原有大小写比较（见 `AutoApprove`）。
fn normalize(text: &str) -> String {
    collapse_whitespace(text).to_lowercase()
}

/// `texts` 中的每一项经 `form` 处理，去掉处理后为空的。
fn non_empty(texts: impl IntoIterator<Item = impl AsRef<str>>, form: fn(&str) -> String) -> Vec<String> {
    texts
        .into_iter()
        .map(|text| form(text.as_ref()))
        .filter(|text| !text.is_empty())
        .collect()
}
