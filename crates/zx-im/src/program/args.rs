//! `zx-im` 的命令行。描述环境而非单次调用的内容都在 config.toml（`zx_app::config::Config`），
//! 服务自己的设置在 im.toml；命令行优先于 agent 与 config.toml 的部分是 [`Overrides`]。

use std::path::PathBuf;

use clap::Parser;
use zx_app::{Asking, Overrides};

#[derive(Parser)]
#[command(
    name = "zx-im",
    version,
    about = "Answer chat messages from IM platforms, one session per conversation, until stopped"
)]
pub(crate) struct Args {
    /// IM service configuration (TOML): platforms, who may use the bot, limits and the session
    /// directory. Not config.toml; see docs/CONFIGURATION.md, section "im.toml".
    #[arg(long)]
    config: PathBuf,

    // 从这里起的选项与 zx-agent 的 `run`、`chat` 相同，除了最后一个，帮助文字也一样：zx-app 不用 clap，
    // 两个程序也不共用代码。
    /// Model id passed to the provider. Defaults to ZX_MODEL, else model in config.toml.
    #[arg(long)]
    model: Option<String>,

    /// Working directory for tools. Defaults to the current directory.
    #[arg(long)]
    cwd: Option<PathBuf>,

    /// Enabled tools, comma-separated. Defaults to the agent's; explicit values replace them.
    #[arg(long, value_delimiter = ',')]
    tools: Option<Vec<String>>,

    /// Maximum model requests per prompt, failed attempts included. Defaults to the agent's.
    #[arg(long)]
    max_model_requests: Option<u32>,

    /// Wall-clock limit per prompt, in seconds. 0 disables it. Defaults to the agent's.
    #[arg(long)]
    timeout_secs: Option<u64>,

    /// Tokens per prompt: input plus output of its model requests, as the provider reports
    /// them. Checked before each request, so the last one may go over. 0 disables it.
    /// Defaults to the agent's.
    #[arg(long)]
    token_budget: Option<u64>,

    /// Spending per prompt, in the unit of the prices in [[models]] of config.toml (any
    /// currency, as long as every price uses it): the cost of its model requests by those
    /// prices. Checked before each request, so the last one may go over. The model must have
    /// prices. 0 disables it. Defaults to the agent's.
    #[arg(long)]
    cost_budget: Option<f64>,

    /// Run every tool call without asking, wherever commands run: bash commands, the tools of
    /// MCP servers and those the agent's permissions.ask lists. Its deny rules and the denied
    /// commands still apply. Refused as root unless execution in config.toml isolates
    /// commands. Anybody in the chats served, and whatever the model reads, can then run
    /// commands as this user: use it in a sandbox.
    #[arg(long)]
    dangerously_skip_approvals: bool,
}

impl Args {
    /// IM 服务的配置文件，以及其他选项中优先于 agent 与 config.toml
    /// 的部分，由应用接收并检查。一次运行对应一个提示词：一次运行所回答的那些消息。
    pub(super) fn into_parts(self) -> (PathBuf, Overrides) {
        let Self {
            config,
            model,
            cwd,
            tools,
            max_model_requests,
            timeout_secs,
            token_budget,
            cost_budget,
            dangerously_skip_approvals,
        } = self;
        let overrides = Overrides {
            model,
            asking: if dangerously_skip_approvals {
                Asking::Never
            } else {
                // 聊天里的审批人回答询问。
                Asking::AsConfigured
            },
            cwd,
            tools,
            max_model_requests,
            timeout_secs,
            token_budget,
            cost_budget,
        };
        (config, overrides)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::CommandFactory;

    use super::*;

    #[test]
    fn takes_a_configuration_file_and_the_shared_settings() {
        let parts = |args: &[&str]| Args::try_parse_from(["zx-im"].iter().chain(args)).map(Args::into_parts);
        let (config, overrides) = parts(&["--config", "im.toml", "--model", "m"]).unwrap();
        assert_eq!(config, Path::new("im.toml"));
        assert_eq!(overrides.max_model_requests, None);
        let (_, overrides) = parts(&["--config", "im.toml", "--model", "m", "--max-model-requests", "3"]).unwrap();
        assert_eq!(overrides.max_model_requests, Some(3));
        assert_eq!(overrides.asking, Asking::AsConfigured);
        let (_, overrides) = parts(&["--config", "im.toml", "--dangerously-skip-approvals"]).unwrap();
        assert_eq!(overrides.asking, Asking::Never);
        assert!(Args::try_parse_from(["zx-im", "--model", "m"]).is_err());
        // 每个对话有自己的文件。
        assert!(Args::try_parse_from(["zx-im", "--config", "im.toml", "--session", "s.jsonl"]).is_err());
    }

    #[test]
    fn cwd_is_the_working_directory_of_tools() {
        let command = Args::command();
        let cwd = command.get_arguments().find(|arg| arg.get_id() == "cwd").unwrap();
        assert_eq!(
            cwd.get_help().unwrap().to_string(),
            "Working directory for tools. Defaults to the current directory"
        );
    }
}
