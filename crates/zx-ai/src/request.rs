//! A model request: the conversation, the tools it declares and how hard the model
//! reasons (pi: `Context`, `ThinkingLevel`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::message::Message;

/// Tool declaration sent to the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    /// The name the model calls the tool by.
    pub name: String,
    /// What the tool does, for the model to choose it by.
    pub description: String,
    /// JSON Schema of the arguments object.
    pub parameters: Value,
}

/// One model request. The system prompt travels in `messages` as system messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    /// The model to ask, by the name its server knows it by.
    pub model: String,
    pub messages: Vec<Message>,
    /// The tools the model may call.
    pub tools: Vec<ToolDef>,
    /// The most tokens the answer may take. `None` leaves it to the provider: the
    /// OpenAI-compatible one sends no limit, and the Anthropic one, whose API requires a limit,
    /// sends a default of its own.
    pub max_tokens: Option<u32>,
    /// How hard a reasoning model should think. `None` sends nothing, leaving the server's
    /// default; each provider maps a level to its own settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
    /// A key for the server's prompt cache, such as the session ID, so that requests of one
    /// conversation reuse the same cache (pi: `prompt_cache_key` from the session ID).
    /// Providers send it only when configured to; the request audit records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
    /// Whether the model takes images
    /// ([`ModelMeta::takes_images`](crate::ModelMeta::takes_images)). When it does not, a
    /// provider sends [`USER_IMAGES_OMITTED`](crate::provider::USER_IMAGES_OMITTED) or
    /// [`TOOL_IMAGES_OMITTED`](crate::provider::TOOL_IMAGES_OMITTED) in place of the images
    /// of a message (pi: `downgradeUnsupportedImages`); the session keeps them.
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub takes_images: bool,
}

impl Request {
    /// A request to `model` of `messages` that declares no tools, leaves the output limit,
    /// the reasoning and the prompt cache to the provider and the server, and sends no images.
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            tools: Vec::new(),
            max_tokens: None,
            reasoning: None,
            cache_key: None,
            takes_images: false,
        }
    }
}

/// How hard a reasoning model thinks before it answers (pi: `ThinkingLevel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reasoning {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl Reasoning {
    /// Every level, from least to most reasoning.
    pub const ALL: [Reasoning; 6] = [
        Reasoning::Off,
        Reasoning::Minimal,
        Reasoning::Low,
        Reasoning::Medium,
        Reasoning::High,
        Reasoning::Xhigh,
    ];

    /// The level's name, as configuration files and commands write it.
    pub fn as_str(self) -> &'static str {
        match self {
            Reasoning::Off => "off",
            Reasoning::Minimal => "minimal",
            Reasoning::Low => "low",
            Reasoning::Medium => "medium",
            Reasoning::High => "high",
            Reasoning::Xhigh => "xhigh",
        }
    }
}

impl std::fmt::Display for Reasoning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Reasoning {
    type Err = String;

    /// A level by its name, ignoring case.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let wanted = text.trim().to_ascii_lowercase();
        Reasoning::ALL
            .into_iter()
            .find(|level| level.as_str() == wanted)
            .ok_or_else(|| {
                let names: Vec<&str> = Reasoning::ALL.iter().map(|level| level.as_str()).collect();
                format!("unknown reasoning level {text:?}; use one of {}", names.join(", "))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_levels_parse_from_the_names_they_are_recorded_by() {
        for level in Reasoning::ALL {
            assert_eq!(level.as_str().parse::<Reasoning>(), Ok(level));
            assert_eq!(serde_json::to_value(level).unwrap(), level.as_str());
            assert_eq!(level.to_string(), level.as_str());
        }
        assert_eq!(" HIGH ".parse::<Reasoning>(), Ok(Reasoning::High));
    }

    #[test]
    fn an_unknown_reasoning_level_is_refused_with_the_levels_there_are() {
        let error = "max".parse::<Reasoning>().unwrap_err();
        assert!(error.contains("off, minimal, low, medium, high, xhigh"), "{error}");
    }
}
