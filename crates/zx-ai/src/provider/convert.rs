//! 消息缺少某些内容或 API 不接受时，每个 provider 改向模型 API 发送什么，以及这类 API 在名字或 ID
//! 中接受的字符。

/// 模型不接受图片时，provider 代替用户消息中的图片发送的内容（pi:
/// `NON_VISION_USER_IMAGE_PLACEHOLDER`）。
pub const USER_IMAGES_OMITTED: &str = "(image omitted: model does not support images)";

/// 模型不接受图片时，provider 代替工具结果中的图片发送的内容（pi:
/// `NON_VISION_TOOL_IMAGE_PLACEHOLDER`）。
pub const TOOL_IMAGES_OMITTED: &str = "(tool image omitted: model does not support images)";

/// `text` 后另起一行接 `note`，`text` 为空白时只有 `note`：provider
/// 用这种方式说明消息的某部分被省略了。
pub fn with_note(text: &str, note: &str) -> String {
    if text.trim().is_empty() {
        note.to_string()
    } else {
        format!("{text}\n{note}")
    }
}

/// 工具调用的结果为空时，provider 作为结果发给模型的内容。
pub const EMPTY_TOOL_RESULT: &str = "(no output)";

/// 工具调用没有结果时（例如被取消的运行留下的调用），provider 作为结果发给模型的内容：各 API
/// 拒绝没有结果的调用。
pub const MISSING_TOOL_RESULT: &str = "No result provided";

/// 把 `text` 换成模型 API 在工具名或调用 ID 中接受的字符：ASCII 字母、数字、`_` 与 `-`，
/// 其他字符都替换为 `_`。长度上限由调用方限制。
pub fn api_identifier(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
