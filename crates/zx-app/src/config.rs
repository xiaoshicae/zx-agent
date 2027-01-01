//! agent 循环之外的配置：zx-agent 主目录、其中的 `config.toml`（说明 agent 在哪里、用什么运行），
//! 以及各 agent（说明 agent 做什么、可以做什么）。加载是同步的、有界的启动 I/O；
//! 装配（`crate::assembly`）用这里加载的内容做出 agent。
//!
//! - `config_file`：`config.toml`：模型、命令在哪里执行、MCP 服务器、关于模型的已知信息，
//!   以及长工具结果保存在哪里
//! - `provider`：其 `[provider]` 表：由哪个 provider 访问模型，以及内置 provider 的键
//! - `definition`：agent：内置的 agent、替换它们的用户文件，以及对结果的检查
//! - `agent_file`：agent 文件：TOML front matter 与说明，以及它怎样叠加在所扩展的内置 agent 之上
//! - `permissions`：agent 的 `[permissions]`：要询问的工具、允许的调用与拒绝的调用，
//!   用策略的语言表达
//! - `context`：项目上下文：从 Git 根目录到工作目录的 `AGENTS.md` 文件
//! - `skills`：agent 的 skills：它们的目录，正文由工具按需读取
//! - `placeholders`：config.toml 与宿主自己文件中的 `${NAME}` 占位符，以及字符串中的凭据
//! - `env`：只在已设置且非空时才算数的环境变量，以及 `${NAME}` 语法本身：
//!   把一个字符串中的占位符替换为变量

mod agent_file;
mod config_file;
mod context;
mod definition;
mod env;
mod permissions;
mod placeholders;
mod provider;
mod skills;

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, ensure};
use serde::de::DeserializeOwned;

pub(crate) use self::agent_file::{ModelRequestLimit, RawLimits, cost_budget};
pub(crate) use self::config_file::{BASE_URL_ENV, SECRET_FILES_ENV};
pub use self::config_file::{CONTAINER, Config, ContainerSettings, LOCAL, McpServerSettings};
pub(crate) use self::context::ProjectContext;
pub use self::definition::Builtin;
pub(crate) use self::definition::{AgentDefinition, HostTools, known_tool, lists};
pub(crate) use self::env::env_value;
pub(crate) use self::permissions::Permissions;
pub use self::placeholders::{Credentials, Holds, expand_table};
pub use self::provider::{ANTHROPIC, OPENAI, ProviderSettings};
pub(crate) use self::provider::{anthropic_config, openai_config};
pub use self::skills::READ_SKILL;
pub(crate) use self::skills::Skill;
use crate::builtin::files::read_text_blocking;

/// 用来代替 `~/.zx-agent` 指定 zx-agent 主目录的变量。
pub const HOME_ENV: &str = "ZX_AGENT_HOME";

/// 在用户的主目录下：zx-agent 主目录，除非 [`HOME_ENV`] 指定了别处。
const HOME_DIR: &str = ".zx-agent";

/// zx-agent 主目录中的配置文件。
pub(crate) const CONFIG_FILE: &str = "config.toml";

/// agent 文件、上下文文件或 skill 正文的最大大小。
pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 64 * 1024;

/// zx-agent 主目录，存放 `config.toml`、`agents/`、`sessions/` 与 `outputs/`：[`HOME_ENV`]
/// 已设置且非空时取它，否则为 `~/.zx-agent`；两者都无从得知时为 `None`。相对路径的 [`HOME_ENV`]
/// 是错误：它会依赖工作目录。不是 UTF-8 的值视为未设置。
pub fn home() -> Result<Option<PathBuf>> {
    match env_value(HOME_ENV) {
        Some(value) => {
            let path = PathBuf::from(value);
            ensure!(
                path.is_absolute(),
                "{HOME_ENV} must be an absolute path, not {}",
                path.display()
            );
            Ok(Some(path))
        }
        None => Ok(std::env::home_dir().map(|home| home.join(HOME_DIR))),
    }
}

/// 以读取 config.toml 的方式读取配置文件：最多 64 KiB 的普通 UTF-8 文件，这也是 agent 文件的上限。
///
/// 同步：用于启动阶段，在任何东西并发运行之前。文件无法读取、不是普通文件、过大或不是 UTF-8
/// 时失败；错误中写明路径。
pub fn read_text(path: &Path) -> Result<String> {
    read_text_blocking(path, MAX_CONFIG_FILE_BYTES)
}

/// 解析配置文件的 TOML 内容。错误写明行、列、原因与键，不引用那一行：它可能写着凭据，
/// 而错误会进日志。
pub fn parse_toml<T: DeserializeOwned>(text: &str) -> Result<T> {
    toml::from_str(text).map_err(|mut error: toml::de::Error| {
        // 没有原文可引用时，错误写出的是键的路径。
        error.set_input(None);
        let reason = without_values(&error);
        let start = error.span().map_or(0, |span| span.start);
        let before = text.char_indices().take_while(|(index, _)| *index < start);
        let (line, column) = before.fold((1, 1), |(line, column), (_, character)| match character {
            '\n' => (line + 1, 1),
            _ => (line, column + 1),
        });
        anyhow!("line {line}, column {column}: {reason}")
    })
}

/// 把配置的 `value` 读成 `T`。错误写明原因与键，不写出字符串的值：占位符已经替换，它可能是凭据，
/// 而错误会进日志。例外是只接受几个词的键，错误会写出不认识的那个词。
pub fn read_value<T: DeserializeOwned>(value: toml::Value) -> Result<T> {
    value.try_into().map_err(|error| anyhow!(without_values(&error)))
}

/// `error` 的一行文字，去掉其中引用的字符串值：serde 的 `invalid type: string "…", expected …`
/// 只留下 `string`。
fn without_values(error: &toml::de::Error) -> String {
    const STRING: &str = "string";
    let message = error.to_string().trim_end().replace('\n', " ");
    let mut kept = String::with_capacity(message.len());
    let mut rest = message.as_str();
    while let Some(at) = rest.find("string \"") {
        let (before, quoted) = rest.split_at(at + STRING.len());
        kept.push_str(before);
        // 值按 `{:?}` 写出：其中的引号前有反斜杠。
        let mut escaped = false;
        let value = &quoted[" \"".len()..];
        let end = value.find(|c| {
            let ends = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        });
        rest = end.map_or("", |end| &value[end + 1..]);
    }
    kept.push_str(rest);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_reads_accept_the_exact_limit_and_reject_oversize_and_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("text");
        let exact = "x".repeat(usize::try_from(MAX_CONFIG_FILE_BYTES).unwrap());
        std::fs::write(&path, &exact).unwrap();
        assert_eq!(read_text(&path).unwrap(), exact);
        std::fs::write(&path, format!("{exact}界")).unwrap();
        assert!(read_text(&path).unwrap_err().to_string().contains("exceeds"));
        std::fs::write(&path, [0xff]).unwrap();
        assert!(read_text(&path).unwrap_err().to_string().contains("UTF-8"));
        assert!(
            read_text(dir.path())
                .unwrap_err()
                .to_string()
                .contains("not a regular file")
        );
    }

    #[cfg(unix)]
    #[test]
    fn special_files_are_refused_before_reading() {
        assert!(
            read_text(Path::new("/dev/null"))
                .unwrap_err()
                .to_string()
                .contains("not a regular file")
        );
    }
}
