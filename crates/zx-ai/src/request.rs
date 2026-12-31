//! 一个模型请求：对话、它声明的工具，以及模型推理的强度（pi: `Context`、`ThinkingLevel`）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::message::Message;

/// 发给模型的工具声明。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    /// 模型调用这个工具时用的名字。
    pub name: String,
    /// 工具做什么，供模型据此选择。
    pub description: String,
    /// 参数对象的 JSON Schema。
    pub parameters: Value,
}

/// 一个模型请求。系统提示词作为 system 消息放在 `messages` 中。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    /// 要询问的模型，以服务端认识的名字表示。
    pub model: String,
    pub messages: Vec<Message>,
    /// 模型可以调用的工具。
    pub tools: Vec<ToolDef>,
    /// 回答最多可用的 token 数。`None` 交给 provider 决定：OpenAI 兼容的 provider 不发送上限，
    /// Anthropic 的 API 要求有上限，它的 provider 发送自己的默认值。
    pub max_tokens: Option<u32>,
    /// 推理模型应当思考到什么程度。`None` 不发送，沿用服务端的默认值；每个 provider
    /// 把级别对应到自己的设置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
    /// 服务端提示词缓存的键，例如会话 ID，让同一对话的请求复用同一份缓存（pi: 由会话 ID 得出的
    /// `prompt_cache_key`）。provider 只在配置要求时发送它；请求审计会记录它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
    /// 模型是否接受图片（[`ModelMeta::takes_images`](crate::ModelMeta::takes_images)）。不接受时，
    /// provider 用 [`USER_IMAGES_OMITTED`](crate::provider::USER_IMAGES_OMITTED) 或
    /// [`TOOL_IMAGES_OMITTED`](crate::provider::TOOL_IMAGES_OMITTED) 代替消息中的图片发送（pi:
    /// `downgradeUnsupportedImages`）；会话仍保留图片。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub takes_images: bool,
}

impl Request {
    /// 向 `model` 发送 `messages` 的请求：不声明工具，输出上限、推理与提示词缓存交给 provider
    /// 与服务端，不发送图片。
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

/// 推理模型在回答前思考到什么程度（pi: `ThinkingLevel`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reasoning {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Reasoning {
    /// 所有级别，按推理从少到多排列。
    pub const ALL: [Reasoning; 7] = [
        Reasoning::Off,
        Reasoning::Minimal,
        Reasoning::Low,
        Reasoning::Medium,
        Reasoning::High,
        Reasoning::Xhigh,
        Reasoning::Max,
    ];

    /// 级别的名字，与配置文件和命令中的写法一致。
    pub fn as_str(self) -> &'static str {
        match self {
            Reasoning::Off => "off",
            Reasoning::Minimal => "minimal",
            Reasoning::Low => "low",
            Reasoning::Medium => "medium",
            Reasoning::High => "high",
            Reasoning::Xhigh => "xhigh",
            Reasoning::Max => "max",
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

    /// 按名字取级别，不区分大小写。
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
        let error = "ultra".parse::<Reasoning>().unwrap_err();
        assert!(error.contains("off, minimal, low, medium, high, xhigh, max"), "{error}");
    }
}
