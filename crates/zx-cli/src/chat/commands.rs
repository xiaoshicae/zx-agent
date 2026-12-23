//! 斜杠命令留在 chat 内处理，从不成为模型的输入。

pub(super) enum Command {
    Empty,
    Prompt(String),
    New,
    Model(Option<String>),
    /// `/reasoning`：显示；`/reasoning <level>`：修改；`/reasoning default`：交给服务端决定。
    Reasoning(Option<String>),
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
    let text = || (!rest.is_empty()).then(|| rest.to_string());
    match name {
        "/new" => bare(Command::New),
        "/quit" => bare(Command::Quit),
        "/help" => bare(Command::Help),
        "/compact" => bare(Command::Compact),
        "/continue" => bare(Command::Continue),
        "/status" => bare(Command::Status),
        "/model" => Command::Model(text()),
        "/reasoning" => Command::Reasoning(text()),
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
        assert!(matches!(parse("/reasoning high"), Command::Reasoning(Some(level)) if level == "high"));
        assert!(matches!(parse("/reasoning"), Command::Reasoning(None)));
        assert!(matches!(parse("/status"), Command::Status));
    }
}
