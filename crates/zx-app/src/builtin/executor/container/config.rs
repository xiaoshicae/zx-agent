//! 容器怎样启动、怎样描述：它的设置与检查（以及命令用户无法使用工作区时启动的发现）、它加入的网络、
//! 它对自身的报告，以及告诉模型命令在哪里运行的提示词段落。

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::builtin::executor::environment::{
    OPENED_LABEL, OS_LABEL, WORKING_DIRECTORY_LABEL, current_time, pretty_name,
};

/// agent 自己以 root 运行或不在 Unix 上时，命令所用的用户：nobody。
const NOBODY: &str = "65534:65534";
/// 启动探测输出中存放 `uname -m` 的那一行的前缀。
pub(super) const ARCH_FIELD: &str = "arch=";
/// 启动探测输出中存放 `uname -r` 的那一行的前缀。
pub(super) const KERNEL_FIELD: &str = "kernel=";
/// 启动探测输出中的一行，其后跟着镜像的 `/etc/os-release`。
pub(super) const OS_RELEASE_HEADER: &str = "--- os-release";

/// 容器能否修改其文件系统的某个部分。配置文件中写作 `readWrite` 或 `readOnly`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Access {
    #[default]
    ReadWrite,
    ReadOnly,
}

/// 怎样启动容器：一个宿主的所有容器共同的部分。各容器不同的工作区交给
/// [`ContainerExecutor::start`](super::ContainerExecutor::start)。
#[derive(Clone, Debug)]
pub struct ContainerConfig {
    /// 要运行的镜像。必须已经在本地；不会拉取。
    pub image: String,
    /// Docker 客户端程序；不是路径时在 `PATH` 上查找。
    pub docker: PathBuf,
    /// 命令能否修改工作区，工作区里是宿主机自己的文件。
    pub workspace_access: Access,
    /// 命令能否修改容器的根文件系统，例如安装软件包。修改随容器一起丢弃。使用 [`Access::ReadOnly`]
    /// 时只有内存中的 `/tmp` 可写。
    pub rootfs_access: Access,
    /// 容器加入的 Docker 网络。
    pub network: Network,
    /// 命令运行所用的 `uid:gid`。不能是 root：维持存活的进程以 root 运行，
    /// 而清理会停止这个用户的所有进程。
    pub user: String,
    /// 内存上限，采用 Docker 的写法，例如 `1g`。
    pub memory: String,
    /// 容器中进程数的上限。
    pub pids_limit: u32,
    /// `zx-agent.session` 标签的值，例如会话 ID。
    pub label: String,
}

impl ContainerConfig {
    /// 默认的内存上限，采用 Docker 的写法。
    pub const DEFAULT_MEMORY: &'static str = "1g";
    /// 默认的进程数上限。
    pub const DEFAULT_PIDS_LIMIT: u32 = 256;

    /// `image` 的默认设置：可写的工作区与根文件系统、`bridge` 网络、agent 自己的
    /// `uid:gid`（这样在工作区里写的文件属于 agent 的用户；agent 以 root 运行或不在 Unix 上时为
    /// nobody，即 `65534:65534`）、[`Self::DEFAULT_MEMORY`] 的内存、[`Self::DEFAULT_PIDS_LIMIT`]
    /// 个进程、没有标签，以及在 `PATH` 上找到的 `docker` 客户端。
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            docker: PathBuf::from("docker"),
            workspace_access: Access::ReadWrite,
            rootfs_access: Access::ReadWrite,
            network: Network::Bridge,
            user: default_user(),
            memory: Self::DEFAULT_MEMORY.into(),
            pids_limit: Self::DEFAULT_PIDS_LIMIT,
            label: String::new(),
        }
    }

    /// 检查设置，与 [`ContainerExecutor::start`](super::ContainerExecutor::start) 在运行 Docker
    /// 之前做的一样：镜像、用户与内存上限不为空，用户不是 root，至少能容纳一个进程，
    /// 网络为容器独有。启动时还会检查容器内的有效 UID，可以发现映射为 0 的用户名。
    pub fn validate(&self) -> Result<(), InvalidContainerConfig> {
        if self.image.trim().is_empty() {
            return Err(InvalidContainerConfig::EmptyImage);
        }
        if self.user.trim().is_empty() {
            return Err(InvalidContainerConfig::EmptyUser);
        }
        // 切分至少得到一段，所以永远用不到默认值。
        let uid = self.user.split(':').next().unwrap_or_default().trim();
        if uid == "root" || uid.parse::<u32>() == Ok(0) {
            return Err(InvalidContainerConfig::RootUser(self.user.clone()));
        }
        if self.memory.trim().is_empty() {
            return Err(InvalidContainerConfig::EmptyMemory);
        }
        if self.pids_limit == 0 {
            return Err(InvalidContainerConfig::ZeroPidsLimit);
        }
        self.network.check()
    }
}

/// [`ContainerConfig`] 中无法使用的设置。`Display` 按结构体中的写法称呼字段；
/// 从自己的文件读取设置的宿主可以匹配变体，写出自己的键名。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidContainerConfig {
    /// `image` 为空。
    #[error("image is empty")]
    EmptyImage,
    /// `user` 为空。
    #[error("user is empty")]
    EmptyUser,
    /// `user`（值在这里给出）是 root，按名字或按 UID 0。
    #[error("user {0:?} is root; commands must run as an unprivileged user")]
    RootUser(String),
    /// `memory` 为空。
    #[error("memory is empty")]
    EmptyMemory,
    /// `pids_limit` 为零。
    #[error("pids_limit must be greater than zero")]
    ZeroPidsLimit,
    /// `network` 没有指明网络。
    #[error("network is empty")]
    EmptyNetwork,
    /// `network`（值在这里给出）会共享沙箱之外的网络命名空间：`host` 或 `container:<name>`。
    #[error(
        "network {0:?} would share a network namespace outside the sandbox; use bridge, none or a network of your own"
    )]
    SharedNetwork(String),
}

/// 容器的命令用户无法以挂载的方式使用工作区，这是
/// [`ContainerExecutor::start`](super::ContainerExecutor::start) 发现的。`Display` 按
/// [`ContainerConfig`] 中的写法称呼能改变这一点的设置；从自己的文件读取设置的宿主可以通过 downcast
/// 找到这个错误，写出自己的键名。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UnusableWorkspace {
    /// `user` 无法读取工作区。
    #[error(
        "user {user} cannot read the workspace {}; make it readable by others, or set `user` to one who can read it",
        .workspace.display()
    )]
    Unreadable { user: String, workspace: PathBuf },
    /// `user` 无法写入以可写方式挂载的工作区。
    #[error(
        "user {user} cannot write the workspace {}; set `user` to its owner, or mount it read-only (`workspace_access: Access::ReadOnly`)",
        .workspace.display()
    )]
    Unwritable { user: String, workspace: PathBuf },
}

/// 检查 `workspace` 能否挂载在它自己的路径上：是绝对路径，是 UTF-8，且不含 `--mount`
/// 会当作字段结束的字符。
pub(super) fn check_workspace(workspace: &Path) -> Result<()> {
    ensure!(
        workspace.is_absolute(),
        "workspace {} is not absolute",
        workspace.display()
    );
    let text = workspace.to_str().context("the workspace path must be UTF-8")?;
    ensure!(
        !text.contains([',', '"', '\n']),
        "workspace {text:?} contains a comma, quote or newline"
    );
    Ok(())
}

/// 容器加入的 Docker 网络。其中永远没有 `host` 与 `container:<name>`：
/// 它们会共享沙箱之外的网络命名空间。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Network {
    /// Docker 默认的 bridge：容器可以访问网络。
    Bridge,
    /// 没有网络。
    None,
    /// 用户定义的网络，按名字指定。
    Named(String),
}

impl Network {
    /// 拒绝为空或会共享沙箱之外命名空间的网络名。
    fn check(&self) -> Result<(), InvalidContainerConfig> {
        let Self::Named(name) = self else {
            return Ok(());
        };
        let lower = name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return Err(InvalidContainerConfig::EmptyNetwork);
        }
        if lower == "host" || lower.starts_with("container:") {
            return Err(InvalidContainerConfig::SharedNetwork(name.clone()));
        }
        Ok(())
    }
}

impl FromStr for Network {
    type Err = InvalidContainerConfig;

    /// `bridge`、`none`（都不区分大小写）或用户定义网络的名字；忽略首尾空白。
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let name = text.trim();
        let network = match name.to_ascii_lowercase().as_str() {
            "bridge" => Self::Bridge,
            "none" => Self::None,
            _ => Self::Named(name.to_string()),
        };
        network.check()?;
        Ok(network)
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bridge => f.write_str("bridge"),
            Self::None => f.write_str("none"),
            Self::Named(name) => f.write_str(name),
        }
    }
}

/// 容器启动时对自身的报告。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Platform {
    /// `/etc/os-release` 的内容；镜像中没有时为空。
    os_release: String,
    /// `uname -r`：容器与宿主机共用的内核。
    kernel: String,
    /// `uname -m`。
    arch: String,
}

/// agent 自己的 `uid:gid`，这样在工作区里写的文件属于它的用户；agent 以 root 运行时为 nobody，
/// 因为命令不能以 root 运行。
#[cfg(unix)]
fn default_user() -> String {
    // SAFETY: getuid 与 getgid 不接受参数，总是成功，也不访问内存。
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    if uid == 0 {
        NOBODY.into()
    } else {
        format!("{uid}:{gid}")
    }
}

#[cfg(not(unix))]
fn default_user() -> String {
    NOBODY.into()
}

/// 启动探测在 `output` 中打印的平台信息。
pub(super) fn parse_platform(output: &str) -> Platform {
    let (head, os_release) = output
        .split_once(&format!("{OS_RELEASE_HEADER}\n"))
        .unwrap_or((output, ""));
    let field = |key: &str| {
        head.lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    Platform {
        os_release: os_release.to_string(),
        kernel: field(KERNEL_FIELD),
        arch: field(ARCH_FIELD),
    }
}

/// 命令在 `config` 启动、挂载了 `workspace` 的容器中运行时，提示词的 `environment` 段落：
/// 容器的系统、工作目录 `cwd`，以及命令能修改和访问什么。`cwd` 是别的目录时，工作区单独占一行写出。
pub(super) fn container_section(config: &ContainerConfig, workspace: &Path, platform: &Platform, cwd: &Path) -> String {
    let name = pretty_name(&platform.os_release).unwrap_or_else(|| "Linux".to_string());
    let access = match config.workspace_access {
        Access::ReadWrite => "writable; changes are made to the host's files",
        Access::ReadOnly => "read-only",
    };
    let (directories, mounted) = if cwd == workspace {
        (
            format!("{WORKING_DIRECTORY_LABEL}{} ({access})", cwd.display()),
            "the working directory",
        )
    } else {
        (
            format!(
                "{WORKING_DIRECTORY_LABEL}{}\nWorkspace: {} ({access})",
                cwd.display(),
                workspace.display()
            ),
            "the workspace",
        )
    };
    let network = match &config.network {
        Network::None => "without network access".to_string(),
        network => format!("with network access (Docker network {network})"),
    };
    let files = match config.rootfs_access {
        Access::ReadWrite => "the container's own files are writable and are discarded with the container".to_string(),
        Access::ReadOnly => format!("outside {mounted} only /tmp is writable"),
    };
    format!(
        "{OS_LABEL}{name}, Linux kernel {} ({}), in a container from image {}\n{OPENED_LABEL}{}\n{directories}\n\
         Isolation: commands run as user {} {network}; {files}.",
        platform.kernel,
        platform.arch,
        config.image,
        current_time(),
        config.user,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ContainerConfig {
        ContainerConfig::new("debian:bookworm-slim")
    }

    #[cfg(unix)]
    #[test]
    fn commands_run_as_the_agents_own_user_unless_it_is_root() {
        use std::os::unix::fs::MetadataExt;
        // 新文件属于进程的用户。它的属组可能是所在目录的属组（如 macOS 上），所以只比较用户。
        let file = tempfile::NamedTempFile::new().unwrap();
        let uid = file.as_file().metadata().unwrap().uid();
        let user = ContainerConfig::new("image").user;
        if uid == 0 {
            assert_eq!(user, NOBODY);
        } else {
            assert_eq!(user.split(':').next(), Some(uid.to_string().as_str()), "{user}");
        }
    }

    #[test]
    fn invalid_settings_are_rejected_before_docker_runs() {
        let cases = [
            (ContainerConfig::new(" "), InvalidContainerConfig::EmptyImage),
            (
                ContainerConfig {
                    user: " ".into(),
                    ..config()
                },
                InvalidContainerConfig::EmptyUser,
            ),
            (
                ContainerConfig {
                    memory: String::new(),
                    ..config()
                },
                InvalidContainerConfig::EmptyMemory,
            ),
            (
                ContainerConfig {
                    pids_limit: 0,
                    ..config()
                },
                InvalidContainerConfig::ZeroPidsLimit,
            ),
            // 直接构造的网络也要遵守解析时的规则。
            (
                ContainerConfig {
                    network: Network::Named("host".into()),
                    ..config()
                },
                InvalidContainerConfig::SharedNetwork("host".into()),
            ),
        ];
        for (config, expected) in cases {
            assert_eq!(config.validate(), Err(expected), "{config:?}");
        }
        assert_eq!(config().validate(), Ok(()));
    }

    #[test]
    fn workspaces_that_docker_cannot_mount_are_rejected_before_docker_runs() {
        for workspace in ["work", "/work,ro", "/work\"x"] {
            assert!(check_workspace(Path::new(workspace)).is_err(), "{workspace:?}");
        }
        check_workspace(Path::new("/work")).unwrap();
    }

    #[test]
    fn networks_shared_with_the_outside_are_refused() {
        for network in ["host", " HOST ", "container:other"] {
            let error = network.parse::<Network>().unwrap_err().to_string();
            assert!(error.contains("outside the sandbox"), "{network:?}: {error}");
        }
        let error = " ".parse::<Network>().unwrap_err().to_string();
        assert!(error.contains("is empty"), "{error}");
    }

    #[test]
    fn network_names_are_read_case_insensitively_and_written_back_as_docker_expects() {
        assert_eq!("bridge".parse::<Network>().unwrap(), Network::Bridge);
        assert_eq!(" None ".parse::<Network>().unwrap(), Network::None);
        assert_eq!("my-net".parse::<Network>().unwrap(), Network::Named("my-net".into()));
        assert_eq!(Network::None.to_string(), "none");
        assert_eq!(Network::Named("my-net".into()).to_string(), "my-net");
    }

    #[test]
    fn commands_must_not_run_as_root() {
        for user in ["0", "0:0", "00:1000", "root", "root:root", " 0 :0"] {
            let config = ContainerConfig {
                user: user.into(),
                ..config()
            };
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("is root"), "{user:?}: {error}");
        }
        for user in ["65534:65534", "1000", "nobody"] {
            let config = ContainerConfig {
                user: user.into(),
                ..config()
            };
            assert!(config.validate().is_ok(), "{user:?}");
        }
    }

    #[test]
    fn the_probe_output_describes_the_platform() {
        let platform = parse_platform(
            "arch=aarch64\nkernel=6.10.14-linuxkit\n--- os-release\nPRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\n",
        );
        assert_eq!(platform.arch, "aarch64");
        assert_eq!(platform.kernel, "6.10.14-linuxkit");
        assert_eq!(platform.os_release, "PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\n");
        assert_eq!(
            parse_platform("arch=x86_64\n"),
            Platform {
                arch: "x86_64".into(),
                ..Platform::default()
            }
        );
    }

    #[test]
    fn the_environment_section_describes_the_container_and_its_isolation() {
        let platform = Platform {
            os_release: "PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\n".into(),
            kernel: "6.10.14-linuxkit".into(),
            arch: "aarch64".into(),
        };
        let open = ContainerConfig {
            user: "1000:1000".into(),
            ..ContainerConfig::new("debian:bookworm-slim")
        };
        let app = Path::new("/srv/app");
        let section = container_section(&open, app, &platform, app);
        let lines: Vec<&str> = section.lines().collect();
        assert_eq!(
            lines[0],
            "OS: Debian GNU/Linux 12 (bookworm), Linux kernel 6.10.14-linuxkit (aarch64), in a container from image debian:bookworm-slim"
        );
        assert!(lines[1].starts_with("Session opened: "), "{section}");
        assert_eq!(
            lines[2],
            "Working directory: /srv/app (writable; changes are made to the host's files)"
        );
        assert_eq!(
            lines[3],
            "Isolation: commands run as user 1000:1000 with network access (Docker network bridge); \
             the container's own files are writable and are discarded with the container."
        );
        let unnamed = Platform::default();
        assert!(container_section(&open, app, &unnamed, app).starts_with("OS: Linux, Linux kernel"));
    }

    fn strict() -> ContainerConfig {
        ContainerConfig {
            user: "65534:65534".into(),
            workspace_access: Access::ReadOnly,
            rootfs_access: Access::ReadOnly,
            network: Network::None,
            ..ContainerConfig::new("debian:bookworm-slim")
        }
    }

    #[test]
    fn a_strict_container_is_described_as_read_only_and_offline() {
        let app = Path::new("/srv/app");
        let section = container_section(&strict(), app, &Platform::default(), app);
        let lines: Vec<&str> = section.lines().collect();
        assert_eq!(lines[2], "Working directory: /srv/app (read-only)");
        assert_eq!(
            lines[3],
            "Isolation: commands run as user 65534:65534 without network access; outside the working directory only /tmp is writable."
        );
    }

    #[test]
    fn a_working_directory_other_than_the_workspace_is_told_apart_from_it() {
        let section = container_section(
            &strict(),
            Path::new("/srv/app"),
            &Platform::default(),
            Path::new("/srv/app/web"),
        );
        let lines: Vec<&str> = section.lines().collect();
        assert_eq!(
            lines[2..4],
            ["Working directory: /srv/app/web", "Workspace: /srv/app (read-only)"]
        );
        assert!(
            lines[4].ends_with("; outside the workspace only /tmp is writable."),
            "{section}"
        );
    }
}
