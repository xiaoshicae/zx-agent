//! 配置文件中的占位符：文件中的每个字符串都可以用 `${NAME}` 引用环境变量，
//! 在读取文件时替换（`env::expand`）。字符串中的凭据按其键区分出来，以便对命令隐藏它们引用的变量，
//! 并从工具输出中脱敏它们的值。

use anyhow::{Result, anyhow};

use super::env::{expand, expand_optional};

/// 配置文件中的一个字符串存放的是什么，按其键判断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holds {
    /// 文本，不论它引用了什么。
    Text,
    /// 凭据，经变量引用或原样写出。
    Credential,
    /// 可以没有的凭据：引用的变量没有值时为空，而不是错误，例如本地模型服务不需要的 API key。
    OptionalCredential,
    /// 引用了变量时是凭据，例如请求头或服务器 URL 中的 token；原样写出时是文本，大多数请求头与 URL
    /// 都是这样。
    Named,
    /// 可能带用户名和密码的服务器 URL（`http://user:password@host`），例如代理的 URL：
    /// 带了其中任何一个时是凭据。
    Address,
}

/// 配置中的凭据。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credentials {
    /// 它们引用的变量，命令不能看到。
    pub variables: Vec<String>,
    /// 它们的值，来自变量或原样写出，要从工具输出中脱敏。
    pub values: Vec<String>,
}

impl Credentials {
    /// 加入 `others`，已有的不重复加。
    pub fn extend(&mut self, others: Credentials) {
        for variable in others.variables {
            if !self.variables.contains(&variable) {
                self.variables.push(variable);
            }
        }
        for value in others.values {
            // 空值里没有要脱敏的内容。
            if !value.is_empty() && !self.values.contains(&value) {
                self.values.push(value);
            }
        }
    }
}

/// 替换 `table`（一个文件或其中一节）中每个字符串的占位符，由 `holds` 判断每个字符串存放的是什么，
/// 传给它的是从 `table` 到该字符串的各级键，不含数组下标；返回找到的凭据。占位符写法不合法、
/// 变量没有值时失败；错误写明键，含数组下标。
pub fn expand_table(table: &mut toml::Table, holds: &dyn Fn(&[&str]) -> Holds) -> Result<Credentials> {
    let mut found = Credentials::default();
    expand_entries(table, &mut Vec::new(), holds, &mut found)?;
    Ok(found)
}

/// 从表到其中一个值的一步。
enum Step {
    Key(String),
    Index(usize),
}

/// 替换 `path` 处 `table` 中各个值的占位符，并把其中的凭据加入 `found`。
fn expand_entries(
    table: &mut toml::Table,
    path: &mut Vec<Step>,
    holds: &dyn Fn(&[&str]) -> Holds,
    found: &mut Credentials,
) -> Result<()> {
    for (key, value) in table.iter_mut() {
        path.push(Step::Key(key.clone()));
        expand_value(value, path, holds, found)?;
        path.pop();
    }
    Ok(())
}

/// 替换 `path` 处 `value` 的占位符，并把其中的凭据加入 `found`。
fn expand_value(
    value: &mut toml::Value,
    path: &mut Vec<Step>,
    holds: &dyn Fn(&[&str]) -> Holds,
    found: &mut Credentials,
) -> Result<()> {
    match value {
        toml::Value::String(text) => expand_text(text, path, holds, found),
        toml::Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                path.push(Step::Index(index));
                expand_value(item, path, holds, found)?;
                path.pop();
            }
            Ok(())
        }
        toml::Value::Table(table) => expand_entries(table, path, holds, found),
        // 它们不引用变量。
        toml::Value::Integer(_) | toml::Value::Float(_) | toml::Value::Boolean(_) | toml::Value::Datetime(_) => Ok(()),
    }
}

/// 替换 `path` 处 `text` 的占位符，它是凭据时，把这个凭据加入 `found`。
fn expand_text(
    text: &mut String,
    path: &[Step],
    holds: &dyn Fn(&[&str]) -> Holds,
    found: &mut Credentials,
) -> Result<()> {
    let keys: Vec<&str> = path
        .iter()
        .filter_map(|step| match step {
            Step::Key(key) => Some(key.as_str()),
            Step::Index(_) => None,
        })
        .collect();
    let holds = holds(&keys);
    let expanded = match holds {
        Holds::OptionalCredential => expand_optional(text),
        Holds::Text | Holds::Credential | Holds::Named | Holds::Address => expand(text),
    }
    .map_err(|error| anyhow!("{}: {error}", shown(path)))?;
    let credential = match holds {
        Holds::Credential | Holds::OptionalCredential => true,
        Holds::Named => !expanded.variables.is_empty(),
        Holds::Address => carries_user(&expanded.value),
        Holds::Text => false,
    };
    if credential {
        found.extend(Credentials {
            variables: expanded.variables,
            values: vec![expanded.value.clone()],
        });
    }
    *text = expanded.value;
    Ok(())
}

/// `url` 是否带用户名或密码：在主机与端口结束之前有 `@`。
pub(super) fn carries_user(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#'])
        .next()
        .is_some_and(|authority| authority.contains('@'))
}

/// 以文件中键的形式表示的 `path`：`mcp[1].headers.X-Api-Key`。
fn shown(path: &[Step]) -> String {
    let mut shown = String::new();
    for step in path {
        match step {
            Step::Key(key) => {
                if !shown.is_empty() {
                    shown.push('.');
                }
                shown.push_str(key);
            }
            Step::Index(index) => shown.push_str(&format!("[{index}]")),
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试文件中的字符串存放的是什么：`secret` 是凭据，`headers` 的值是请求头，`proxy` 是地址，
    /// `key` 是可以没有的凭据。
    fn holds(keys: &[&str]) -> Holds {
        match keys {
            [.., "secret"] => Holds::Credential,
            [.., "headers", _] => Holds::Named,
            [.., "proxy"] => Holds::Address,
            ["key"] => Holds::OptionalCredential,
            _ => Holds::Text,
        }
    }

    #[test]
    fn every_string_is_expanded_and_only_credentials_are_kept_apart() {
        // 每个环境都有的变量，这样测试无须设置变量。
        let path = std::env::var("PATH").unwrap();
        let mut table: toml::Table = toml::from_str(
            "plain = \"${PATH}\"\nsecret = \"literal-secret\"\n\
             [[servers]]\nsecret = \"x${PATH}\"\nheaders = { A = \"team-a\", B = \"Bearer ${PATH}\" }\n\
             numbers = [1, \"$${PATH}\"]\n",
        )
        .unwrap();
        let found = expand_table(&mut table, &holds).unwrap();
        assert_eq!(table["plain"].as_str(), Some(path.as_str()));
        let server = &table["servers"][0];
        assert_eq!(server["numbers"][1].as_str(), Some("${PATH}"));
        assert_eq!(server["headers"]["A"].as_str(), Some("team-a"));
        assert_eq!(found.variables, ["PATH"]);
        assert_eq!(
            found.values,
            [
                // 按键的顺序，表会保持键有序。
                "literal-secret".to_string(),
                format!("Bearer {path}"),
                format!("x{path}")
            ]
        );
    }

    #[test]
    fn an_optional_credential_is_empty_where_a_variable_has_no_value_and_keeps_every_variable() {
        // 后面的变量有值：它同样要对命令隐藏。
        let mut table: toml::Table = toml::from_str("key = \"${ZX_APP_TEST_UNSET_VARIABLE}-${PATH}\"").unwrap();
        let found = expand_table(&mut table, &holds).unwrap();
        assert_eq!(table["key"].as_str(), Some(""));
        assert_eq!(found.variables, ["ZX_APP_TEST_UNSET_VARIABLE", "PATH"]);
        assert!(found.values.is_empty());
    }

    #[test]
    fn an_address_is_a_credential_when_it_carries_a_user_or_password() {
        let mut table: toml::Table = toml::from_str(
            "[a]\nproxy = \"http://user:secret@proxy:3128\"\n[b]\nproxy = \"http://proxy:3128/a@b\"\n\
             [c]\nproxy = \"http://token@proxy\"\n[d]\nproxy = \"http://proxy:3128\"\n",
        )
        .unwrap();
        let found = expand_table(&mut table, &holds).unwrap();
        // 主机之后的 `@` 不属于用户名。
        assert_eq!(found.values, ["http://user:secret@proxy:3128", "http://token@proxy"]);
        assert!(found.variables.is_empty());
    }

    #[test]
    fn an_error_names_the_key_with_the_indexes() {
        let mut table: toml::Table =
            toml::from_str("[[servers]]\n[[servers]]\nheaders = { B = \"${ZX_APP_TEST_UNSET_VARIABLE}\" }\n").unwrap();
        let error = expand_table(&mut table, &holds).unwrap_err().to_string();
        assert_eq!(
            error,
            "servers[1].headers.B: names ${ZX_APP_TEST_UNSET_VARIABLE}, which is not set"
        );
        let mut table: toml::Table = toml::from_str("plain = \"${broken\"").unwrap();
        assert!(
            expand_table(&mut table, &holds)
                .unwrap_err()
                .to_string()
                .starts_with("plain: ${broken is no placeholder")
        );
    }
}
