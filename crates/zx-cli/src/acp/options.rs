//! 会话的配置选项，客户端显示为选择器：模型（config.toml 列出的某个，或会话正在用的那个）
//! 与推理级别。它们随打开会话的响应一起给出；会话空闲时 `session/set_config_option` 修改其中一项，
//! 与 chat 的 `/model`、`/reasoning` 一样。

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption, SetSessionConfigOptionRequest,
};
use agent_client_protocol::{Error, ErrorCode};
use anyhow::Result;
use zx_ai::{ModelMeta, Provider, Reasoning};
use zx_core::Session;
use zx_core::session::SessionError;

/// 选择模型的选项。
const MODEL: &str = "model";
/// 设置推理级别的选项。
const REASONING: &str = "reasoning";
/// 把级别交给服务端决定的推理级别。
const SERVER_DEFAULT: &str = "default";

/// `session` 当前的选项；会话正在运行或已关闭时返回错误。
pub(super) fn of(
    session: &Session,
    models: &HashMap<String, ModelMeta>,
) -> Result<Vec<SessionConfigOption>, SessionError> {
    Ok(vec![
        model_option(&session.model()?, models),
        reasoning_option(session.reasoning()?),
    ])
}

/// 按 `request` 的要求修改 `session`（其模型经 `provider` 请求），返回修改后的选项。
/// 不属于该选项可选值的值、agent 没有的选项以及正在运行的会话都会被拒绝，什么都不改。
pub(super) fn set(
    session: &Session,
    provider: &Arc<dyn Provider>,
    models: &HashMap<String, ModelMeta>,
    request: &SetSessionConfigOptionRequest,
) -> Result<Vec<SessionConfigOption>> {
    let option: &str = &request.config_id.0;
    let Some(value) = request.value.as_value_id().map(|value| value.0.as_ref()) else {
        return Err(invalid(format!("option {option:?} takes one of its choices")).into());
    };
    match option {
        MODEL => {
            if !models.contains_key(value) && session.model().map_err(refusal)? != value {
                return Err(invalid(format!("unknown model {value:?}: config.toml lists no such model")).into());
            }
            session.set_model(Arc::clone(provider), value).map_err(refusal)?;
        }
        REASONING => {
            let level = if value == SERVER_DEFAULT {
                None
            } else {
                Some(value.parse::<Reasoning>().map_err(invalid)?)
            };
            session.set_reasoning(level).map_err(refusal)?;
        }
        other => return Err(invalid(format!("unknown option {other:?}")).into()),
    }
    of(session, models).map_err(refusal)
}

/// 模型选项：config.toml 列出的模型中的 `current`。
fn model_option(current: &str, models: &HashMap<String, ModelMeta>) -> SessionConfigOption {
    let mut ids: BTreeSet<&str> = models.keys().map(String::as_str).collect();
    ids.insert(current);
    let choices: Vec<SessionConfigSelectOption> = ids
        .into_iter()
        .map(|id| SessionConfigSelectOption::new(id.to_string(), id))
        .collect();
    SessionConfigOption::select(MODEL, "Model", current.to_string(), choices)
        .description("The model the next prompts ask".to_string())
        .category(SessionConfigOptionCategory::Model)
}

/// 推理选项：每个级别，以及服务端的默认值。
fn reasoning_option(current: Option<Reasoning>) -> SessionConfigOption {
    let default = SessionConfigSelectOption::new(SERVER_DEFAULT, SERVER_DEFAULT)
        .description("Send no reasoning setting; the server decides".to_string());
    let choices: Vec<SessionConfigSelectOption> = std::iter::once(default)
        .chain(
            Reasoning::ALL
                .into_iter()
                .map(|level| SessionConfigSelectOption::new(level.as_str(), level.as_str())),
        )
        .collect();
    let current = current.map_or(SERVER_DEFAULT, Reasoning::as_str);
    SessionConfigOption::select(REASONING, "Reasoning", current, choices)
        .description("How much the model reasons before it answers".to_string())
        .category(SessionConfigOptionCategory::ThoughtLevel)
}

/// 参数无法被 agent 使用的请求。
fn invalid(message: String) -> Error {
    Error::new(ErrorCode::INVALID_PARAMS, message)
}

/// 会话此刻无法修改时的错误：它有回合在运行，或已关闭。
fn refusal(error: SessionError) -> anyhow::Error {
    match error {
        SessionError::Busy => invalid("a turn is running; change the option once it has ended".to_string()).into(),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{SessionConfigKind, SessionConfigSelectOptions};

    use super::*;

    /// 选择型选项的当前值与可选值。
    fn select(option: &SessionConfigOption) -> (String, Vec<String>) {
        let SessionConfigKind::Select(select) = &option.kind else {
            panic!("not a select: {option:?}");
        };
        let SessionConfigSelectOptions::Ungrouped(choices) = &select.options else {
            panic!("grouped: {option:?}");
        };
        (
            select.current_value.0.to_string(),
            choices.iter().map(|choice| choice.value.0.to_string()).collect(),
        )
    }

    #[test]
    fn the_model_option_offers_the_listed_models_and_the_one_in_use() {
        let models = HashMap::from([
            ("b".to_string(), ModelMeta::default()),
            ("a".to_string(), ModelMeta::default()),
        ]);
        let listed = model_option("b", &models);
        assert_eq!(listed.category, Some(SessionConfigOptionCategory::Model));
        assert_eq!(
            select(&listed),
            ("b".to_string(), vec!["a".to_string(), "b".to_string()])
        );
        let unlisted = model_option("aa", &models);
        assert_eq!(select(&unlisted).1, ["a", "aa", "b"]);
    }

    #[test]
    fn the_reasoning_option_offers_every_level_and_the_server_default() {
        let option = reasoning_option(None);
        assert_eq!(option.category, Some(SessionConfigOptionCategory::ThoughtLevel));
        let (current, choices) = select(&option);
        assert_eq!(current, "default");
        assert_eq!(
            choices,
            ["default", "off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(select(&reasoning_option(Some(Reasoning::High))).0, "high");
    }
}
