//! 会话的命令在哪里执行：按 config.toml 在 `execution` 中所给名字登记的工厂为每个会话启动执行环境。
//! 内置的有 `local`（本机）与 `container`（每个会话一个 Docker 容器），后者带有所需的检查，失败以
//! config.toml 的说法报告；宿主用
//! [`Application::register_executor`](super::Application::register_executor) 登记其他执行环境。

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use zx_util::registry::Registry;

use crate::builtin::executor::{ContainerConfig, ContainerExecutor, Executor, LocalExecutor, UnusableWorkspace};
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
    /// 它的长工具结果在本机上存放的目录，agent 不启用 read_output 时为 `None`。隔离环境同样不能触及它。
    pub outputs: Option<&'a Path>,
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
        // 几次同步读取元数据：两个位置途经的目录的真实路径。
        check_outside("the session file", session.location, session.cwd)?;
        check_outside("toolOutput.directory", session.outputs, session.cwd)?;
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

/// 检查 agent 自己在本机使用的 `path`（`what`）不经过 `cwd`，容器能读写整个工作目录：那里的会话文件会被读到
/// （只遮住一个路径，指向它的硬链接和旁边较早的会话文件仍然可读），那里的目录与文件会被换成链接，
/// 让 agent 代为读写本机的其他文件。没有这个路径时为 `None`。
fn check_outside(what: &str, path: Option<&Path>, cwd: &Path) -> Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    let absolute = std::path::absolute(path).with_context(|| format!("cannot resolve {}", path.display()))?;
    // 除 `..` 以外，每一段都按名字在它的上一级目录里查找，还不存在的会建在那里，所以上一级也不能在 `cwd` 中。
    let searched = absolute
        .ancestors()
        .filter(|at| at.file_name().is_some())
        .filter_map(Path::parent);
    let inside = std::iter::once(absolute.as_path())
        .chain(searched)
        .any(|at| at.canonicalize().is_ok_and(|real| real.starts_with(cwd)));
    anyhow::ensure!(
        !inside,
        "container execution needs {what} outside the working directory, which the container can read: {}; keep it outside {}",
        path.display(),
        cwd.display()
    );
    Ok(())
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

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_path_is_outside_only_when_no_part_of_it_is_looked_up_in_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cwd = root.join("work");
        std::fs::create_dir_all(cwd.join("nested")).unwrap();
        std::fs::create_dir(root.join("home")).unwrap();
        // 工作目录里指向外面的链接，与外面指向工作目录的链接。
        symlink(root.join("home"), cwd.join("out")).unwrap();
        symlink(&cwd, root.join("in")).unwrap();
        let check = |path: &str| check_outside("the file", Some(&root.join(path)), &cwd);

        for inside in [
            "work",
            "work/missing/file",
            "work/out/file",
            "work/nested/../../home/file",
            "in",
            "in/file",
        ] {
            let error = check(inside).unwrap_err().to_string();
            assert!(
                error.contains("needs the file outside the working directory"),
                "{inside}: {error}"
            );
        }
        for outside in ["home/file", "home/missing/file", "work/../home/file", "workshop"] {
            assert!(check(outside).is_ok(), "{outside}");
        }
        check_outside("the file", None, &cwd).unwrap();
    }
}
