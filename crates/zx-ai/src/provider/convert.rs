//! What every provider sends a model API in place of what a message lacks or the API
//! does not take, and the characters such an API takes in a name or an ID.

/// What a provider sends in place of the images of a user message when the model takes none
/// (pi: `NON_VISION_USER_IMAGE_PLACEHOLDER`).
pub const USER_IMAGES_OMITTED: &str = "(image omitted: model does not support images)";

/// What a provider sends in place of the images of a tool result when the model takes none
/// (pi: `NON_VISION_TOOL_IMAGE_PLACEHOLDER`).
pub const TOOL_IMAGES_OMITTED: &str = "(tool image omitted: model does not support images)";

/// `text` followed by `note` on a line of its own, or `note` alone when `text` is blank: how
/// a provider says that something of a message was left out.
pub fn with_note(text: &str, note: &str) -> String {
    if text.trim().is_empty() {
        note.to_string()
    } else {
        format!("{text}\n{note}")
    }
}

/// What a provider sends the model as the result of a tool call whose result is empty.
pub const EMPTY_TOOL_RESULT: &str = "(no output)";

/// What a provider sends the model as the result of a tool call that has none, such as one a
/// cancelled run left behind: the APIs refuse a call without a result.
pub const MISSING_TOOL_RESULT: &str = "No result provided";

/// `text` in the characters model APIs take in a tool's name or a call's ID: ASCII letters,
/// digits, `_` and `-`, with every other character replaced by `_`. How long it may be is the
/// caller's to bound.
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
