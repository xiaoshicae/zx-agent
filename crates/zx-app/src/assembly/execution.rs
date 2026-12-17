//! 会话的命令在哪里执行：按 config.toml 在 `execution` 中所给名字登记的工厂为每个会话启动执行环境。
//! 内置的有 `local`（本机）与 `container`（每个会话一个 Docker 容器），后者带有所需的检查，失败以
//! config.toml 的说法报告；宿主用
//! [`Application::register_executor`](super::Application::register_executor) 登记其他执行环境。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use zx_agent::builtin::executor::{ContainerConfig, ContainerExecutor, Executor, LocalExecutor, UnusableWorkspace};
use zx_util::registry::Registry;

use crate::config::{CONTAINER, Config, ContainerSettings, LOCAL};

/// 为指名它的 config.toml `execution` 启动执行环境，每个会话用它执行命令。
#[async_trait]
pub trait ExecutorFactory: Send + Sync {
    /// 命令是否在本机之外的隔离环境中执行：只有这样 agent
    /// 才可以批准所有调用（`permissions.approveAll`）。工厂不声明时视为不隔离。
    fn isolates(&self) -> bool {
        false
    }

    /// `session` 的执行环境，在会话创建或打开时启动，保留到会话关闭。无法启动时失败。
    async fn start(&self, session: ExecutorSession<'_>) -> Result<Arc<dyn Executor>>;
}

/// 要为之启动执行环境的会话。
pub struct ExecutorSession<'a> {
    /// 它的工作目录，已存在。
    pub cwd: &'a Path,
    /// 它的 ID，用于给为它启动的东西加标签。
    pub id: &'a str,
    /// 它的记录在本机上存放的位置：它的文件，或文件所在的目录；在内存或宿主的存储中时为 `None`。
    /// 能读取工作目录的隔离环境不能触及它们。
    pub location: Option<&'a Path>,
    /// 命令不能看到的变量：API key 与其他凭据的变量。
    pub hidden_env: &'a [String],
}

/// 每个应用都有的执行环境：`local`，以及使用 `[container]` 设置的 `container`。
pub(super) fn built_in(container: &ContainerSettings) -> Registry<dyn ExecutorFactory> {
    let local: Arc<dyn ExecutorFactory> = Arc::new(Local);
    let container: Arc<dyn ExecutorFactory> = Arc::new(Container(container.clone()));
    Registry::new(
        "executor",
        vec![(LOCAL.to_string(), local), (CONTAINER.to_string(), container)],
    )
}

/// `config` 中有其 `execution` 用不到的 `[container]` 设置时启动给出的提示：`execution`
/// 指名别的执行环境时这张表可以留着，但其中的设置都不生效；为 `local` 时命令在本机执行。
pub(super) fn unused_container_notice(config: &Config) -> Option<String> {
    let execution = config.execution.as_str();
    if execution == CONTAINER || config.container == ContainerSettings::default() {
        return None;
    }
    let instead = if execution == LOCAL {
        format!(
            "execution is {execution:?}, and commands run on this machine; execution = {CONTAINER:?} runs them in a container"
        )
    } else {
        format!("execution is {execution:?}; execution = {CONTAINER:?} runs commands in a container")
    };
    Some(format!(
        "[container] the [container] settings of config.toml are not used: {instead}"
    ))
}

/// 在本机以 agent 的用户身份执行命令，去掉隐藏的变量。
struct Local;

#[async_trait]
impl ExecutorFactory for Local {
    async fn start(&self, session: ExecutorSession<'_>) -> Result<Arc<dyn Executor>> {
        Ok(Arc::new(LocalExecutor {
            hidden_env: session.hidden_env.to_vec(),
        }))
    }
}

/// 在为每个会话启动、以会话 ID 加标签的 Docker 容器中执行命令，使用 `[container]` 的设置；
/// 命令看不到 agent 的任何环境变量。
struct Container(ContainerSettings);

#[async_trait]
impl ExecutorFactory for Container {
    fn isolates(&self) -> bool {
        true
    }

    /// 配置错误在容器启动之前报告。
    async fn start(&self, session: ExecutorSession<'_>) -> Result<Arc<dyn Executor>> {
        // 几次同步读取元数据：位置中尚不存在的部分，以及其余部分的真实路径。
        check_session_outside(session.location, session.cwd)?;
        let config = ContainerConfig {
            label: session.id.into(),
            ..self.0.container_config()?
        };
        let container = ContainerExecutor::start(config, session.cwd)
            .await
            .map_err(in_config_terms)
            .context("cannot start the container")?;
        Ok(Arc::new(container))
    }
}

/// 容器能读取整个工作目录，所以会话文件必须在它之外：只遮住一个路径，
/// 指向它的硬链接和旁边较早的会话文件仍然可读。`location` 是会话文件或存放它的目录；在内存中时为
/// `None`。
fn check_session_outside(location: Option<&Path>, cwd: &Path) -> Result<()> {
    if let Some(path) = location {
        anyhow::ensure!(
            !resolve_location(path)?.starts_with(cwd),
            "container execution needs the session file outside the working directory, which the container can read: {}; keep the sessions outside {}",
            path.display(),
            cwd.display()
        );
    }
    Ok(())
}

/// 把最深的已存在祖先解析之后的 `path`，这样尚不存在的文件也按它将被创建的位置比较。
fn resolve_location(path: &Path) -> Result<PathBuf> {
    let absolute = std::env::current_dir()
        .context("cannot find the current directory")?
        .join(path);
    let mut existing = absolute.as_path();
    let mut missing = Vec::new();
    while std::fs::symlink_metadata(existing).is_err() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                existing = parent;
            }
            _ => break,
        }
    }
    let mut resolved = existing
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", existing.display()))?;
    resolved.extend(missing.iter().rev());
    Ok(resolved)
}

/// 容器启动失败的 `error`，其中提及执行环境设置的建议改用 config.toml 的键来表述。
fn in_config_terms(error: anyhow::Error) -> anyhow::Error {
    let Some(problem) = error.downcast_ref::<UnusableWorkspace>() else {
        return error;
    };
    let message = match problem {
        UnusableWorkspace::Unreadable { user, workspace } => format!(
            "user {user} cannot read the workspace {}; make it readable by others, or set container.user",
            workspace.display()
        ),
        UnusableWorkspace::Unwritable { user, workspace } => format!(
            "user {user} cannot write the workspace {}; set container.user to its owner, or mount it read-only (container.workspace = \"readOnly\")",
            workspace.display()
        ),
    };
    anyhow::anyhow!(message)
}
