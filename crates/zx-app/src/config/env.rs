//! 只在有内容时才算数的环境变量，以及配置文件中以 `${NAME}` 引用它们的值，可以像 shell 与 Docker
//! Compose 那样写默认值：`${NAME:-default}` 或 `${NAME-default}`（pi: `resolveConfigValue`，
//! 但没有其 `!command`；pi 没有默认值）。pi 的 `$NAME` 写法被拒绝而不是当作文本，这样为 shell
//! 写的值在读取时就失败，而不是在使用时才出问题，例如 API key 被发成 `$OPENAI_API_KEY`。

use std::fmt;

/// 环境变量 `name` 已设置且非空时的值。
///
/// 不是 UTF-8 的值里不会有可用的 key、token、地址或路径：视为未设置。
pub(crate) fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// 替换了占位符的值，以及其中引用的变量。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Expanded {
    pub(crate) value: String,
    /// 占位符引用的变量，按书写顺序，每个一次，不论替换它们的是变量的值还是默认值。
    pub(crate) variables: Vec<String>,
}

/// 值中的占位符无法替换的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unexpandable {
    /// `${` 没有对应的 `}`，或在 `}` 之前有变量名与默认值以外的内容；保存原样写法。
    Malformed(String),
    /// `$` 后面紧跟变量名，即 shell 的 `$NAME`：这里应写 `${NAME}`，表示文本时写 `$$NAME`。
    /// 保存变量名。
    Unbraced(String),
    /// 没有默认值、却未设置或为空的变量。
    Unset(String),
}

impl fmt::Display for Unexpandable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(written) => write!(
                formatter,
                "{written} is no placeholder: write ${{NAME}}, ${{NAME:-default}} or ${{NAME-default}}, NAME of letters, digits and _ and the default without $; or $$ for a $"
            ),
            Self::Unbraced(name) => write!(
                formatter,
                "${name} is no placeholder: write ${{{name}}} for the variable, or $${name} for the text"
            ),
            Self::Unset(name) => write!(formatter, "names ${{{name}}}, which is not set"),
        }
    }
}

/// 把 `text` 中的每个占位符替换掉、每个 `$$` 换成 `$` 后的结果；其他 `$` 保持原样，
/// 但后面紧跟变量名的（即 shell 的 `$NAME`）除外。`${NAME}` 取环境变量 NAME 的值，
/// 它必须已设置且非空；`${NAME:-default}` 在 NAME 未设置或为空时取 `default`，`${NAME-default}`
/// 只在未设置时取。不是 UTF-8 的值视为未设置。占位符写法不合法、出现 `$NAME`、
/// 变量既没有值也没有默认值时失败。
pub(crate) fn expand(text: &str) -> Result<Expanded, Unexpandable> {
    // 与 `env_value` 不同，空值也算有值：`${NAME-default}` 保留它。不是 UTF-8
    // 的值与那里一样算作没有值。
    expand_with(text, |name| std::env::var(name).ok())
}

/// [`expand`]，由 `lookup` 给出变量的值：未设置时为 `None`，已设置但为空时为空字符串。
fn expand_with(text: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<Expanded, Unexpandable> {
    let mut expanded = Expanded {
        value: String::with_capacity(text.len()),
        variables: Vec::new(),
    };
    for part in parts(text)? {
        match part {
            Part::Text(text) => expanded.value.push_str(text),
            Part::Variable(name, fallback) => {
                expanded.value.push_str(&fallback.replacing(name, lookup(name))?);
                if !expanded.variables.iter().any(|known| known == name) {
                    expanded.variables.push(name.to_string());
                }
            }
        }
    }
    Ok(expanded)
}

/// `text` 引用的变量，按书写顺序，每个一次，不论是否已设置、是否有默认值。占位符写法不合法或出现
/// `$NAME` 时失败。
pub(crate) fn variables(text: &str) -> Result<Vec<String>, Unexpandable> {
    let mut names: Vec<String> = Vec::new();
    for part in parts(text)? {
        if let Part::Variable(name, _) = part
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// 值的一个片段：原样的文本，或变量所占的位置。
enum Part<'a> {
    Text(&'a str),
    Variable(&'a str, Fallback<'a>),
}

/// 变量没有值时用什么占它的位置。
enum Fallback<'a> {
    /// 什么都不用：`${NAME}` 需要一个值，空值不算。
    Required,
    /// `${NAME:-default}`：变量未设置或为空时用默认值。
    IfUnsetOrEmpty(&'a str),
    /// `${NAME-default}`：只在变量未设置时用默认值。
    IfUnset(&'a str),
}

impl Fallback<'_> {
    /// 值为 `value` 的变量 `name` 的位置上放什么。
    fn replacing(&self, name: &str, value: Option<String>) -> Result<String, Unexpandable> {
        match (value, self) {
            (Some(value), Self::IfUnset(_)) => Ok(value),
            (Some(value), Self::Required | Self::IfUnsetOrEmpty(_)) if !value.is_empty() => Ok(value),
            (_, Self::IfUnsetOrEmpty(default) | Self::IfUnset(default)) => Ok((*default).to_string()),
            (_, Self::Required) => Err(Unexpandable::Unset(name.to_string())),
        }
    }

    /// 默认值；没有时为空。
    fn default(&self) -> &str {
        match self {
            Self::Required => "",
            Self::IfUnsetOrEmpty(default) | Self::IfUnset(default) => default,
        }
    }
}

/// `text` 的各个片段，`$$` 表示一个 `$`。变量名前的 `$` 被拒绝。
fn parts(text: &str) -> Result<Vec<Part<'_>>, Unexpandable> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(dollar) = rest.find('$') {
        let (before, from_dollar) = rest.split_at(dollar);
        parts.push(Part::Text(before));
        let after = &from_dollar[1..];
        if let Some(beyond) = after.strip_prefix('$') {
            parts.push(Part::Text("$"));
            rest = beyond;
        } else if let Some(inside) = after.strip_prefix('{') {
            let end = inside
                .find('}')
                .ok_or_else(|| Unexpandable::Malformed(from_dollar.to_string()))?;
            let within = &inside[..end];
            let (name, fallback) =
                placeholder(within).ok_or_else(|| Unexpandable::Malformed(format!("${{{within}}}")))?;
            parts.push(Part::Variable(name, fallback));
            rest = &inside[end + 1..];
        } else if let Some(name) = unbraced_name(after) {
            return Err(Unexpandable::Unbraced(name.to_string()));
        } else {
            parts.push(Part::Text("$"));
            rest = after;
        }
    }
    parts.push(Part::Text(rest));
    Ok(parts)
}

/// 占位符 `${within}` 的变量与默认值（如果它是占位符）。
fn placeholder(within: &str) -> Option<(&str, Fallback<'_>)> {
    let name_end = within
        .find(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        // 只有变量名。
        .unwrap_or(within.len());
    let (name, rest) = within.split_at(name_end);
    let fallback = if rest.is_empty() {
        Fallback::Required
    } else if let Some(default) = rest.strip_prefix(":-") {
        Fallback::IfUnsetOrEmpty(default)
    } else {
        Fallback::IfUnset(rest.strip_prefix('-')?)
    };
    // 默认值中的 `$` 看起来像其中的占位符，而它并不会展开。
    (is_name(name) && !fallback.default().contains('$')).then_some((name, fallback))
}

/// `after`（`$` 之后的内容）开头的变量名，与 shell 读取 `$NAME` 的方式相同：一个字母或 `_`，
/// 之后是字母、数字与 `_`。
fn unbraced_name(after: &str) -> Option<&str> {
    let first = after.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let end = after
        .find(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .unwrap_or(after.len());
    Some(&after[..end])
}

/// `name` 在这里能否作为环境变量名：由字母、数字与 `_` 组成，不以数字开头。
fn is_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的变量：`KEY` 与 `HOST` 已设置，`EMPTY` 已设置但为空，其他都未设置。
    fn lookup(name: &str) -> Option<String> {
        match name {
            "KEY" => Some("sk-1".into()),
            "HOST" => Some("proxy.internal".into()),
            "EMPTY" => Some(String::new()),
            _ => None,
        }
    }

    #[test]
    fn a_placeholder_is_replaced_by_its_variable_and_the_variables_are_said_once() {
        let expanded = expand_with("http://${HOST}:3128/${KEY}?k=${KEY}", lookup).unwrap();
        assert_eq!(expanded.value, "http://proxy.internal:3128/sk-1?k=sk-1");
        assert_eq!(expanded.variables, ["HOST", "KEY"]);
        assert_eq!(variables("${KEY}${HOST}${KEY}").unwrap(), ["KEY", "HOST"]);
    }

    #[test]
    fn a_default_takes_the_place_of_an_unset_variable_and_with_a_colon_of_an_empty_one() {
        for (text, expected) in [
            ("${MISSING:-d}", "d"),
            ("${EMPTY:-d}", "d"),
            ("${KEY:-d}", "sk-1"),
            ("${MISSING-d}", "d"),
            ("${EMPTY-d}", ""),
            ("${KEY-d}", "sk-1"),
            ("${MISSING:-}", ""),
            ("${MISSING-http://h:1/a-b c 默认}", "http://h:1/a-b c 默认"),
        ] {
            assert_eq!(expand_with(text, lookup).unwrap().value, expected, "{text}");
        }
        // 有默认值的变量同样算作被引用，以便凭据隐藏它。
        let expanded = expand_with("${MISSING:-x}${KEY-y}", lookup).unwrap();
        assert_eq!(expanded.variables, ["MISSING", "KEY"]);
        assert_eq!(variables("${MISSING:-x}${KEY-y}").unwrap(), ["MISSING", "KEY"]);
        // 环境：PATH 已设置，ZX_APP_TEST_UNSET 未设置。
        assert_eq!(expand("${ZX_APP_TEST_UNSET:-d}").unwrap().value, "d");
        assert_eq!(expand("${PATH-d}").unwrap().value, std::env::var("PATH").unwrap());
    }

    #[test]
    fn a_dollar_is_written_as_two_and_one_before_no_name_stays_as_it_is() {
        let expanded = expand_with("pa$$word $5 cost$ $-x $.多字节$", lookup).unwrap();
        assert_eq!(expanded.value, "pa$word $5 cost$ $-x $.多字节$");
        assert!(expanded.variables.is_empty());
        assert_eq!(expand_with("$${KEY}", lookup).unwrap().value, "${KEY}");
        assert_eq!(expand_with("$$HOME", lookup).unwrap().value, "$HOME");
    }

    #[test]
    fn a_name_after_a_dollar_is_refused_for_want_of_braces() {
        for (text, name) in [
            ("$OPENAI_API_KEY", "OPENAI_API_KEY"),
            ("Bearer $KEY", "KEY"),
            ("${HOST}:$_PORT1/x", "_PORT1"),
        ] {
            assert_eq!(
                expand_with(text, lookup),
                Err(Unexpandable::Unbraced(name.into())),
                "{text}"
            );
            assert_eq!(variables(text), Err(Unexpandable::Unbraced(name.into())), "{text}");
        }
        assert_eq!(
            Unexpandable::Unbraced("KEY".into()).to_string(),
            "$KEY is no placeholder: write ${KEY} for the variable, or $$KEY for the text"
        );
    }

    #[test]
    fn a_malformed_placeholder_and_a_variable_without_value_or_default_are_refused() {
        for (text, expected) in [
            ("${KEY", Unexpandable::Malformed("${KEY".into())),
            ("x ${}", Unexpandable::Malformed("${}".into())),
            ("${1KEY}", Unexpandable::Malformed("${1KEY}".into())),
            // shell 的子串截取及其他形式在这里都不是默认值。
            ("${KEY:1}", Unexpandable::Malformed("${KEY:1}".into())),
            ("${KEY:=d}", Unexpandable::Malformed("${KEY:=d}".into())),
            ("${:-d}", Unexpandable::Malformed("${:-d}".into())),
            // 默认值中的占位符也不是。
            ("${KEY:-${HOST}}", Unexpandable::Malformed("${KEY:-${HOST}".into())),
            ("${KEY-a$$b}", Unexpandable::Malformed("${KEY-a$$b}".into())),
            ("${MISSING}", Unexpandable::Unset("MISSING".into())),
            ("${EMPTY}", Unexpandable::Unset("EMPTY".into())),
        ] {
            assert_eq!(expand_with(text, lookup), Err(expected), "{text}");
        }
        assert_eq!(
            Unexpandable::Unset("KEY".into()).to_string(),
            "names ${KEY}, which is not set"
        );
        // 是否设置不影响引用了哪些变量。
        assert_eq!(variables("${MISSING}").unwrap(), ["MISSING"]);
        assert!(variables("${MISSING").is_err());
    }

    proptest::proptest! {
        /// 任意文本只要把每个 `$` 写成两个，读回来就是它本身，且不引用任何变量。
        #[test]
        fn doubled_dollars_read_back_as_the_text(text in "[A-Za-z0-9_${}:\\- ]{0,24}") {
            let expanded = expand_with(&text.replace('$', "$$"), lookup).unwrap();
            proptest::prop_assert_eq!(expanded, Expanded { value: text, variables: Vec::new() });
        }

        /// 变量的值按原样使用：其中的占位符不展开。
        #[test]
        fn a_value_is_taken_as_it_is(value in "[A-Za-z${}:\\- ]{1,16}") {
            let expanded = expand_with("${SET}", |_| Some(value.clone())).unwrap();
            proptest::prop_assert_eq!(expanded.value, value);
        }
    }
}
