//! 宿主自己的部件（[`HostParts`]）：它加给每个 agent 的工具、钩子、策略与提示词段落，
//! 以及它登记的、由 config.toml 按名字选用的 provider 与执行环境。

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Error, Result, ensure};
use zx_ai::PREAMBLE;
use zx_core::agent::MODEL_SECTION;
use zx_core::compaction::Summarizer;
use zx_core::hooks::Hook;
use zx_core::policy::ToolPolicy;
use zx_core::tools::Tool;
use zx_util::registry::Registry;

use super::agent::{APPROVALS, BUILT_IN_HOOKS, BUILT_IN_POLICIES};
use super::{ExecutorFactory, ProviderFactory, SessionTools, execution, provider, setup};
use crate::config::{ContainerSettings, HostTools, known_tool, lists};
use crate::otel::TraceHook;

/// 宿主给出的部件，每个 agent 都用它们，与装配自带的同等对待。[`Application`](super::Application)
/// 的 `add_*`、`set_*` 与 `register_*` 填写它；名字重复到构建 agent 时才报告
/// （[`check_names`](Self::check_names)）。
pub(super) struct HostParts {
    /// 宿主导出追踪时，把每个会话的运行导出为追踪的钩子。
    pub(super) traces: Option<TraceHook>,
    /// 加给每个会话的提示词段落，形式为 `(name, content)`。
    pub(super) sections: Vec<(String, String)>,
    /// 与内置工具一样，在 agent 启用的地方提供。
    pub(super) tools: Vec<Arc<dyn Tool>>,
    /// 为每个会话做出工具的部件，在每个会话中提供。
    pub(super) session_tools: Vec<Arc<dyn SessionTools>>,
    /// 钩子与策略，按名字，排在装配自带的之后。
    pub(super) hooks: Vec<(String, Arc<dyn Hook>)>,
    pub(super) policies: Vec<(String, Arc<dyn ToolPolicy>)>,
    /// 代替 agent 的模型生成摘要的部件。
    pub(super) summarizer: Option<Arc<dyn Summarizer>>,
    /// config.toml 可以在 `provider.api` 中指名的 provider，以及可以在 `execution`
    /// 中指名的执行环境：先是内置的，再是宿主的。
    pub(super) providers: Registry<dyn ProviderFactory>,
    pub(super) executors: Registry<dyn ExecutorFactory>,
}

impl HostParts {
    /// 宿主还没有给出任何部件：只有内置的 provider，以及内置的执行环境，其中容器按 `container` 设置。
    pub(super) fn new(container: &ContainerSettings) -> Self {
        Self {
            traces: None,
            sections: Vec::new(),
            tools: Vec::new(),
            session_tools: Vec::new(),
            hooks: Vec::new(),
            policies: Vec::new(),
            summarizer: None,
            providers: provider::built_in(),
            executors: execution::built_in(container),
        }
    }

    /// 宿主的工具与它给每个会话的工具的名字，agent 可以列出它们。
    pub(super) fn tool_names(&self) -> HostTools {
        HostTools {
            own: self.tools.iter().map(|tool| tool.name().to_string()).collect(),
            session: self.session_tools.iter().flat_map(|tools| tools.names()).collect(),
        }
    }

    /// agent 的工具 `enabled` 列出的宿主工具，与列出内置工具的方式相同。
    pub(super) fn enabled_tools(&self, enabled: &[String]) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.iter().filter(|tool| lists(enabled, tool.name()))
    }

    /// 拒绝与已有部件重名的宿主部件。provider 或执行环境不能以已被占用的名字登记。
    /// 宿主的工具与它给每个会话的工具，不能与内置工具、彼此或 MCP 服务器的工具 `mcp` 同名：
    /// 会话到创建时才得到内置工具与会话自己的工具，内核要到那时才能拒绝。宿主的钩子不能与内置钩子或
    /// 它的其他钩子同名，策略之间也一样：内核的钩子链与策略链靠名字区分它们。宿主的提示词段落与装配的
    /// 段落并列添加，所以不能与那些段落、agent 的说明或宿主的其他段落同名。
    pub(super) fn check_names(&self, mcp: &[Arc<dyn Tool>]) -> Result<()> {
        self.providers.check_names().map_err(Error::msg)?;
        self.executors.check_names().map_err(Error::msg)?;
        let HostTools { own, session } = self.tool_names();
        let mut tools: HashSet<&str> = mcp.iter().map(|tool| tool.name()).collect();
        for name in own.iter().chain(&session) {
            ensure!(
                !known_tool(name),
                "the host's tool {name:?} has the name of a built-in tool"
            );
            ensure!(
                tools.insert(name),
                "the host's tool {name:?} has a name that a tool of an MCP server or another of the host's tools goes by"
            );
        }
        if let Some(name) = taken(&self.hooks, BUILT_IN_HOOKS) {
            anyhow::bail!(
                "the host's hook {name:?} has a name that a built-in hook or another of the host's hooks goes by"
            );
        }
        if let Some(name) = taken(&self.policies, BUILT_IN_POLICIES) {
            anyhow::bail!(
                "the host's policy {name:?} has a name that a built-in policy or another of the host's policies goes by"
            );
        }
        let of_the_assembly = setup::SECTION_NAMES
            .into_iter()
            .chain([PREAMBLE, APPROVALS, MODEL_SECTION]);
        if let Some(name) = taken(&self.sections, of_the_assembly) {
            anyhow::bail!(
                "the host's prompt section {name:?} has a name that the agent's instructions, a section of the assembly or another of the host's goes by"
            );
        }
        Ok(())
    }
}

/// `parts` 中第一个名字已被 `built_in` 或更早的部件占用的，它的名字。
fn taken<'p, T>(parts: &'p [(String, T)], built_in: impl IntoIterator<Item = &'p str>) -> Option<&'p str> {
    let mut seen: HashSet<&str> = built_in.into_iter().collect();
    parts
        .iter()
        .map(|(name, _)| name.as_str())
        .find(|name| !seen.insert(name))
}
