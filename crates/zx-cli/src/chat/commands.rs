//! 斜杠命令留在 chat 内处理，从不成为模型的输入。

use zx_ai::Reasoning;

/// 把推理级别交给服务端决定的写法。
pub(super) const SERVER_DEFAULT: &str = "default";

pub(super) enum Command {
    Empty,
    Prompt(String),
    New,
    Model(Option<String>),
    /// `/reasoning`。
    ShowReasoning,
    /// `/reasoning <level>`；[`SERVER_DEFAULT`] 时为 `None`。
    SetReasoning(Option<Reasoning>),
    Compact,
    /// 不带新输入继续。
    Continue,
    Status,
    Quit,
    Help,
    Invalid(String),
}

/// 解析一行。
pub(super) fn parse(line: &str) -> Command {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Command::Empty;
    }
    if !trimmed.starts_with('/') {
        return Command::Prompt(line.to_string());
    }
    let (name, rest) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed, ""));
    let rest = rest.trim();
    // 带了命令不接受的文本时为无效命令。
    let bare = |command| if rest.is_empty() { command } else { unknown(name) };
    match name {
        "/new" => bare(Command::New),
        "/quit" => bare(Command::Quit),
        "/help" => bare(Command::Help),
        "/compact" => bare(Command::Compact),
        "/continue" => bare(Command::Continue),
        "/status" => bare(Command::Status),
        "/model" => Command::Model((!rest.is_empty()).then(|| rest.to_string())),
        "/reasoning" if rest.is_empty() => Command::ShowReasoning,
        "/reasoning" if rest.eq_ignore_ascii_case(SERVER_DEFAULT) => Command::SetReasoning(None),
        "/reasoning" => rest
            .parse()
            .map_or_else(Command::Invalid, |level| Command::SetReasoning(Some(level))),
        _ => unknown(name),
    }
}

fn unknown(name: &str) -> Command {
    Command::Invalid(format!("unknown command or arguments: {name}; use /help"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_input_keeps_its_unicode_and_whitespace() {
        assert!(matches!(parse("  你好  "), Command::Prompt(text) if text == "  你好  "));
        assert!(matches!(parse("第一行\n/quit"), Command::Prompt(text) if text == "第一行\n/quit"));
        assert!(matches!(parse(" \t"), Command::Empty));
    }

    #[test]
    fn slash_commands_validate_arguments_instead_of_forwarding_them_to_the_model() {
        for invalid in [
            "/new extra",
            "/quit extra",
            "/compact extra",
            "/continue extra",
            "/status extra",
            "/sessions",
            "/resume 0b7c",
            "/fork",
            "/tree",
            "/branch 1a2b",
            "/queue all",
            "/unknown",
        ] {
            assert!(matches!(parse(invalid), Command::Invalid(_)), "{invalid}");
        }
        assert!(matches!(parse("/model next"), Command::Model(Some(model)) if model == "next"));
        assert!(matches!(parse("/model"), Command::Model(None)));
        assert!(matches!(parse("/reasoning"), Command::ShowReasoning));
        assert!(matches!(
            parse("/reasoning high"),
            Command::SetReasoning(Some(Reasoning::High))
        ));
        assert!(matches!(parse("/reasoning Default"), Command::SetReasoning(None)));
        assert!(matches!(parse("/reasoning harder"), Command::Invalid(why) if why.contains("harder")));
        assert!(matches!(parse("/status"), Command::Status));
    }
}
