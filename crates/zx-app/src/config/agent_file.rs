//! agent 文件：TOML front matter 位于第一行 `+++` 与下一行 `+++` 之间，之后是说明。
//! 文件按同一条规则叠加在它所扩展的 agent 之上：文件设置的每个键整体替换继承的值，列表也一样；
//! `permissions`、`limits`、`context` 与 `compaction` 这几张表则逐键叠加。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use zx_core::agent::RunLimits;
use zx_core::compaction;
use zx_core::compaction::{BYTES_PER_TOKEN, InvalidConfig, MAX_SOURCE_BYTES, MAX_SUMMARY_TOKENS, TokenTrigger};

use super::permissions::RawPermissions;
use super::skills::Skill;
use super::{AgentDefinition, Builtin};

/// 开始与结束 front matter 的行。
const DELIMITER: &str = "+++";

/// 解析好的 agent 文件，还没有叠加到任何东西上。
pub(super) struct AgentFile {
    front: FrontMatter,
    /// 说明：结束的 `+++` 之后的文本，去掉开头的空行。
    body: String,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct FrontMatter {
    extends: Option<Builtin>,
    tools: Option<Vec<String>>,
    continue_on_length: Option<u32>,
    permissions: RawPermissions,
    limits: RawLimits,
    context: RawContext,
    skills: Option<Vec<Skill>>,
    compaction: RawCompaction,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct RawCompaction {
    trigger_bytes: Option<usize>,
    /// 0 关闭 token 触发；不设时交给所用模型的上下文窗口决定（[`settle_token_trigger`]）。
    trigger_tokens: Option<u64>,
    /// 跟随上下文窗口的 token 触发在窗口之下留出的余量。
    reserve_tokens: Option<u64>,
    keep_recent_bytes: Option<usize>,
    max_summary_tokens: Option<u32>,
    timeout_secs: Option<u64>,
}

/// agent 文件的 `[limits]`，以及宿主在 agent 之上给出的预算（[`Overrides`](crate::Overrides)）：
/// 给出的每一项都替换 agent 的值。
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct RawLimits {
    pub(crate) max_model_requests: Option<ModelRequestLimit>,
    /// 0 取消所扩展 agent 设置的时间上限。
    pub(crate) timeout_secs: Option<u64>,
    /// 0 取消所扩展 agent 设置的预算。
    pub(crate) token_budget: Option<u64>,
    /// 单位与 `[[models]]` 的单价相同；0 取消所扩展 agent 设置的预算。
    pub(crate) cost_budget: Option<f64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ModelRequestLimit {
    Count(u32),
    Unlimited(Unlimited),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Unlimited {
    Unlimited,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct RawContext {
    discover: Option<bool>,
    files: Option<Vec<PathBuf>>,
}

impl AgentFile {
    /// 把 `text` 拆成 front matter 与说明，并读取 front matter。
    pub(super) fn parse(text: &str) -> Result<Self> {
        let mut lines = text.split_inclusive('\n');
        ensure!(
            lines.next().is_some_and(|line| line.trim_end() == DELIMITER),
            "the first line must be {DELIMITER}, which opens the TOML front matter"
        );
        let mut front = String::new();
        let mut closed = false;
        for line in lines.by_ref() {
            if line.trim_end() == DELIMITER {
                closed = true;
                break;
            }
            front.push_str(line);
        }
        ensure!(closed, "no line {DELIMITER} closes the front matter");
        let body = lines.collect::<String>().trim_start_matches(['\n', '\r']).to_string();
        let front = toml::from_str(&front).context("invalid front matter")?;
        Ok(Self { front, body })
    }

    /// 文件所扩展的内置 agent。
    pub(super) fn extends(&self) -> Option<Builtin> {
        self.front.extends
    }

    /// 文件是否有自己的说明。
    pub(super) fn has_instructions(&self) -> bool {
        !self.body.trim().is_empty()
    }

    /// 把这个文件叠加在 `agent` 之上。路径相对于文件所在的目录 `parent` 解析。
    pub(super) fn apply(self, agent: &mut AgentDefinition, parent: &Path) -> Result<()> {
        if self.has_instructions() {
            agent.instructions = self.body;
        }
        let FrontMatter {
            // 之前已读过：它选定了这个文件要叠加的 agent。
            extends: _,
            tools,
            continue_on_length,
            permissions,
            limits,
            context: RawContext { discover, files },
            skills,
            compaction,
        } = self.front;
        if let Some(tools) = tools {
            agent.tools = tools;
        }
        if let Some(count) = continue_on_length {
            agent.max_continuations = count;
        }
        permissions.apply(&mut agent.permissions)?;
        limits.apply(&mut agent.limits)?;
        if let Some(discover) = discover {
            agent.context.discover = discover;
        }
        if let Some(files) = files {
            agent.context.files = files.into_iter().map(|path| parent.join(path)).collect();
        }
        if let Some(skills) = skills {
            agent.skills = skills
                .into_iter()
                .map(|mut skill| {
                    skill.path = parent.join(skill.path);
                    skill
                })
                .collect();
        }
        compaction.apply(&mut agent.compaction);
        Ok(())
    }
}

impl RawLimits {
    /// 把这些叠加在 `limits` 之上。负数或非有限的花费预算是错误。
    pub(crate) fn apply(self, limits: &mut RunLimits) -> Result<()> {
        let Self {
            max_model_requests,
            timeout_secs,
            token_budget,
            cost_budget: cost,
        } = self;
        if let Some(requests) = max_model_requests {
            limits.max_model_requests = match requests {
                ModelRequestLimit::Count(count) => Some(count),
                ModelRequestLimit::Unlimited(Unlimited::Unlimited) => None,
            };
        }
        if let Some(secs) = timeout_secs {
            limits.timeout = (secs > 0).then(|| Duration::from_secs(secs));
        }
        if let Some(tokens) = token_budget {
            limits.token_budget = (tokens > 0).then_some(tokens);
        }
        if let Some(amount) = cost {
            limits.cost_budget = cost_budget(amount).context("limits.costBudget")?;
        }
        Ok(())
    }
}

/// 花费预算，单位与单价相同，由 agent 文件或宿主给出：0 取消预算。负数与非有限的金额是错误。
pub(crate) fn cost_budget(amount: f64) -> Result<Option<f64>> {
    ensure!(
        amount.is_finite() && amount >= 0.0,
        "a cost budget must be zero (none) or a positive amount, not {amount}"
    );
    Ok((amount > 0.0).then_some(amount))
}

impl RawCompaction {
    fn apply(self, config: &mut compaction::Config) {
        let Self {
            trigger_bytes,
            trigger_tokens,
            reserve_tokens: reserve,
            keep_recent_bytes,
            max_summary_tokens,
            timeout_secs,
        } = self;
        if let Some(bytes) = trigger_bytes {
            config.trigger_bytes = (bytes > 0).then_some(bytes);
        }
        if let Some(tokens) = trigger_tokens {
            config.trigger_tokens = (tokens > 0).then_some(TokenTrigger::Above(tokens));
        }
        // 只有没有文件设置过的 token 触发才跟随窗口，位于其余量之下。
        if let Some(tokens) = reserve
            && let Some(TokenTrigger::BelowWindow { reserve_tokens }) = &mut config.trigger_tokens
        {
            *reserve_tokens = tokens;
        }
        if let Some(bytes) = keep_recent_bytes {
            config.keep_recent_bytes = bytes;
        }
        if let Some(tokens) = max_summary_tokens {
            config.max_summary_tokens = tokens;
        }
        if let Some(secs) = timeout_secs {
            config.timeout = Duration::from_secs(secs);
        }
    }
}

/// 内核拒绝的 `[compaction]` 设置，以 agent 文件中的键来表述；在 agent 文件中 0 表示关闭触发。
pub(super) fn compaction_error(error: &InvalidConfig) -> anyhow::Error {
    let message = match error {
        InvalidConfig::ZeroKeepRecentBytes => "compaction.keepRecentBytes must be greater than zero".to_string(),
        // `triggerTokens = 0` 关闭 token 触发，所以不会有文件走到这里。
        InvalidConfig::ZeroTriggerTokens => {
            "compaction.triggerTokens must be greater than zero (0 turns the token trigger off)".to_string()
        }
        InvalidConfig::TriggerTokensWithinKept => format!(
            "compaction.triggerTokens must exceed compaction.keepRecentBytes / {BYTES_PER_TOKEN}, the tokens the kept recent messages take"
        ),
        InvalidConfig::TriggerBytesWithinKept => {
            "compaction.triggerBytes must exceed compaction.keepRecentBytes (0 turns the byte trigger off)".to_string()
        }
        InvalidConfig::TriggerBytesBeyondSource => format!(
            "compaction.triggerBytes may exceed compaction.keepRecentBytes by at most {MAX_SOURCE_BYTES} bytes, the most a summary reads"
        ),
        InvalidConfig::MaxSummaryTokens => format!("compaction.maxSummaryTokens must be 1..={MAX_SUMMARY_TOKENS}"),
        InvalidConfig::ZeroTimeout => "compaction.timeoutSecs must be greater than zero".to_string(),
    };
    anyhow::anyhow!(message)
}

/// 在 agent 的所有文件都应用之后确定 `config` 的 token 触发。没有文件设置过的 token 触发，
/// 在字节触发开启时跟随所用模型的上下文窗口（[`TokenTrigger::BelowWindow`]），否则关闭：
/// 此时没有任何东西开启自动摘要。
pub(super) fn settle_token_trigger(config: &mut compaction::Config) {
    if config.trigger_bytes.is_none() && matches!(config.trigger_tokens, Some(TokenTrigger::BelowWindow { .. })) {
        config.trigger_tokens = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_front_matter_is_between_the_first_two_delimiter_lines() {
        let file = AgentFile::parse("+++\nextends = \"assistant\"\n+++\n\nDo the task.\n+++\n").unwrap();
        assert_eq!(file.extends(), Some(Builtin::Assistant));
        assert_eq!(file.body, "Do the task.\n+++\n");
        let crlf = AgentFile::parse("+++\r\ntools = []\r\n+++\r\nBody\r\n").unwrap();
        assert_eq!(crlf.body, "Body\r\n");
        assert!(!AgentFile::parse("+++\n+++\n \n").unwrap().has_instructions());
    }

    #[test]
    fn a_file_without_front_matter_or_its_end_is_refused() {
        for (text, expected) in [
            ("", "the first line must be +++"),
            ("Just instructions.\n", "the first line must be +++"),
            ("\n+++\ntools = []\n+++\n", "the first line must be +++"),
            (
                "+++\ntools = []\nInstructions.\n",
                "no line +++ closes the front matter",
            ),
            ("+++\ntools = [\n+++\n", "invalid front matter"),
            ("+++\nname = 'x'\n+++\n", "unknown field `name`"),
        ] {
            let error = format!("{:#}", AgentFile::parse(text).err().unwrap());
            assert!(error.contains(expected), "{text:?}: {error}");
        }
    }
}
