//! 装配为每个会话准备的东西：命令在哪里执行、在那里工作的工具、工作目录中长工具结果的存储，
//! 以及描述机器、项目与 skills 的提示词段落，后面是宿主自己的工具与段落。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use zx_core::agent::{SessionParts, SessionSetup};
use zx_core::hooks::HookChain;
use zx_core::tools::Tool;
use zx_core::transcript::TranscriptHeader;

use super::execution::{ExecutorFactory, ExecutorSession};
use super::{SessionPlace, SessionTools};
use crate::builtin::output_store::{OutputStore, OutputStoreConfig, SpillOutputs};
use crate::builtin::tools;
use crate::builtin::tools::{EXECUTOR_TOOL_NAMES, FileMutationQueue, READ_OUTPUT};
use crate::config::{ProjectContext, READ_SKILL};

/// agent 的每个会话自己得到的东西，在会话创建或打开时做出，保留到会话关闭：命令在容器中执行时，
/// 容器属于这个会话。
pub(super) struct PerSession {
    /// agent 启用的工具，按名字：执行环境的工具为每个会话的工作目录做出；不论命令在哪里执行，
    /// read_skill 与 read_output 都读取本机的文件。
    pub(super) enabled_tools: Vec<String>,
    /// agent 从会话的工作目录读取哪些项目说明。
    pub(super) context: ProjectContext,
    /// agent 启用 read_skill 时，read_skill 及供提示词使用的 skills 目录。各会话共用这个工具；
    /// 它与每个会话自己的工具列在一起，并保持它在其中的位置。
    pub(super) skills: Option<(Arc<dyn Tool>, String)>,
    /// 启动每个会话执行环境的部件：config.toml 在 `execution` 中指名的那个。
    pub(super) executor_factory: Arc<dyn ExecutorFactory>,
    /// 命令不能看到的变量。
    pub(super) hidden_env: Vec<String>,
    pub(super) tool_timeout: Duration,
    /// agent 启用 read_output 时长工具结果的去处。
    pub(super) tool_output: OutputStoreConfig,
    /// 会话存放的地方，隔离环境必须读不到它。
    pub(super) place: SessionPlace,
    /// 每个文件的修改队列，由进程中的所有会话共用。
    pub(super) file_queue: Arc<FileMutationQueue>,
    /// 宿主加在装配自带段落之后的段落，形式为 `(name, content)`。
    pub(super) host_sections: Vec<(String, String)>,
    /// 为每个会话做出宿主自己工具的部件，排在装配的工具之后。
    pub(super) session_tools: Vec<Arc<dyn SessionTools>>,
}

/// 会话得到的提示词段落：命令在哪里执行、AGENTS.md 等项目说明，以及模型可以读取的 skills 目录。
const ENVIRONMENT: &str = "environment";
const PROJECT_CONTEXT: &str = "project_context";
const AVAILABLE_SKILLS: &str = "available_skills";
/// 这些段落的名字，按顺序。
pub(super) const SECTION_NAMES: [&str; 3] = [ENVIRONMENT, PROJECT_CONTEXT, AVAILABLE_SKILLS];
/// 存储会话长工具结果的钩子，与所有会话共用的钩子（`agent::hooks`）按同一方式命名。
pub(super) const SPILL_OUTPUTS: &str = "spill_outputs";

#[async_trait]
impl SessionSetup for PerSession {
    /// 每次创建或打开会话时：查看一次工作目录、读取项目说明，这是同步操作，但量小，
    /// 并受说明大小上限的约束；然后启动会话的执行环境，例如容器。
    async fn setup(&self, header: &TranscriptHeader) -> Result<SessionParts> {
        let cwd = Path::new(&header.cwd);
        // 新会话的目录刚刚解析过；再次打开的会话，其目录可能在此期间已经不在了。
        anyhow::ensure!(
            cwd.is_dir(),
            "the session's working directory no longer exists: {}; a session goes on in the directory it started in",
            cwd.display()
        );
        let context = self.context.section(cwd).context(
            "cannot load project instructions; an agent with discover = false under [context] skips AGENTS.md discovery",
        )?;
        let mut hooks = HookChain::new();
        let mut on_this_machine: Vec<Arc<dyn Tool>> = Vec::new();
        let mut catalog = "";
        if let Some((tool, skill_catalog)) = &self.skills {
            on_this_machine.push(tool.clone());
            catalog = skill_catalog;
        }
        if self.enabled_tools.iter().any(|name| name == READ_OUTPUT) {
            let store = OutputStore::new(cwd, self.tool_output.clone())?;
            // 自己分页输出的工具不受此限：它们的一页不会再次存储。
            let paging = [READ_OUTPUT, READ_SKILL, tools::READ_FILE];
            let (spill, reader) = SpillOutputs::with_reader(store, paging.map(String::from).to_vec());
            hooks.push(SPILL_OUTPUTS, Arc::new(spill));
            on_this_machine.push(Arc::new(reader));
        }
        let location = self.place.location(cwd);
        let executor = self
            .executor_factory
            .start(ExecutorSession {
                cwd,
                id: &header.id,
                location: location.as_deref(),
                hidden_env: &self.hidden_env,
            })
            .await?;
        let environment = executor.environment_section(cwd);
        // agent 的工具在加载时已检查过：执行环境工具以外的就是 `on_this_machine` 中的那些。
        let on_executor: Vec<String> = self
            .enabled_tools
            .iter()
            .filter(|name| EXECUTOR_TOOL_NAMES.contains(&name.as_str()))
            .cloned()
            .collect();
        let mut tools = tools::executor_tools(&on_executor, self.tool_timeout, &executor, &self.file_queue)?;
        tools.extend(on_this_machine);
        tools.extend(self.session_tools.iter().flat_map(|factory| factory.tools(header)));
        let mut prompt_sections = vec![
            (ENVIRONMENT.to_string(), environment),
            (PROJECT_CONTEXT.to_string(), context),
            (AVAILABLE_SKILLS.to_string(), catalog.to_string()),
        ];
        prompt_sections.extend(self.host_sections.iter().cloned());
        Ok(SessionParts {
            tools,
            hooks,
            prompt_sections,
        })
    }
}
