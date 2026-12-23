//! 分成具名段落的系统提示词，记录在对话中（pi: packages/ai 中的 `SystemMessage`，coding-agent 中的
//! `buildSystemPromptSections` 与 `diffSystemPromptSections`）。
//!
//! 对话的第一条 system 消息设定提示词；之后的只带有变化的段落。由于每个版本都留在会话记录中，
//! 会话文件能显示每个请求用的是哪个提示词；而以内联方式更新时，较早的请求始终是较晚请求的前缀，
//! 所以模型能看到提示词何时变化，provider 的提示词缓存也继续有效。

use serde::{Deserialize, Serialize};

use crate::message::Message;

/// 第一次之后的系统提示词改动如何发送。各 provider 的设置说明每种方式在它的协议里意味着什么。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SystemUpdates {
    /// 把各版本合并为开头的一份提示词，所有服务端都接受。改动会改写对话的开头，缓存复用得更少。
    #[default]
    Collapse,
    /// 在改动原来的位置作为 system 消息发送，较早的消息仍是前缀。服务端必须接受对话中途的 system 消息。
    Inline,
}

/// 最先渲染且不带标签的段落的名字（pi: `preamble`）。
pub const PREAMBLE: &str = "preamble";

/// 一个系统提示词：先是开头段落，然后是其他段落，每段包在以其名字命名的标签中。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemPrompt {
    /// 按渲染顺序排列的 `(name, content)`；名字唯一。
    sections: Vec<(String, String)>,
}

impl SystemPrompt {
    /// 以 `instructions` 为开头段落、没有其他段落的提示词。
    pub fn new(instructions: &str) -> Self {
        Self::default().with_section(PREAMBLE, instructions)
    }

    /// 设置段落 `name`，同名的段落原地替换。空白内容不写入，所以可选段落可以无条件传入。
    pub fn with_section(mut self, name: &str, content: &str) -> Self {
        let content = content.trim();
        if !content.is_empty() {
            self.set(name, content);
        }
        self
    }

    /// 提示词是否没有任何段落。
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// 完整的提示词文本。
    pub fn render(&self) -> String {
        let parts: Vec<String> = self
            .sections
            .iter()
            .map(|(name, content)| render_section(name, content))
            .collect();
        parts.join("\n\n")
    }

    /// 按顺序应用 `messages` 中的 system 消息后得到的提示词。
    pub fn from_transcript(messages: &[Message]) -> Self {
        let mut prompt = Self::default();
        for message in messages {
            if let Message::System(system) = message {
                prompt.apply(&system.sections);
            }
        }
        prompt
    }

    /// 把 `self` 变成 `next` 的改动：先是新增或改动的段落，按 `next` 中的顺序，
    /// 然后是删除的段落（pi: `diffSystemPromptSections`）。
    pub fn diff(&self, next: &SystemPrompt) -> Vec<SectionChange> {
        let changed = next
            .sections
            .iter()
            .filter(|(name, content)| self.get(name) != Some(content.as_str()))
            .map(|(name, content)| SectionChange {
                name: name.clone(),
                content: Some(content.clone()),
            });
        let removed = self
            .sections
            .iter()
            .filter(|(name, _)| next.get(name).is_none())
            .map(|(name, _)| SectionChange {
                name: name.clone(),
                content: None,
            });
        changed.chain(removed).collect()
    }

    /// 按顺序应用 `changes`。改动的段落保留原位；新段落放在最后。
    pub fn apply(&mut self, changes: &[SectionChange]) {
        for change in changes {
            match &change.content {
                Some(content) => self.set(&change.name, content),
                None => self.sections.retain(|(name, _)| *name != change.name),
            }
        }
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.sections
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, content)| content.as_str())
    }

    fn set(&mut self, name: &str, content: &str) {
        match self.sections.iter_mut().find(|(existing, _)| existing == name) {
            Some((_, existing)) => *existing = content.to_string(),
            None => self.sections.push((name.to_string(), content.to_string())),
        }
    }
}

/// 对一个段落的改动（pi: `SystemMessage.sections` 中的一项）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SectionChange {
    /// 段落的名字，例如 [`PREAMBLE`]。
    pub name: String,
    /// 新内容；`None` 表示删除该段落。
    pub content: Option<String>,
}

/// 记录在对话中的一次系统提示词改动（pi: `SystemMessage`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessage {
    /// 这条消息设置或删除的段落；第一条 system 消息设置全部段落。
    pub sections: Vec<SectionChange>,
    /// 改动被记录的时间，自 Unix 纪元以来的毫秒数。
    pub timestamp: u64,
}

impl SystemMessage {
    /// 告诉持有较早提示词的模型发生了什么变化的文字（pi: `renderSystemMessageUpdate`）。
    pub fn render_update(&self) -> String {
        let parts: Vec<String> = self
            .sections
            .iter()
            .map(|change| match &change.content {
                Some(content) => format!(
                    "Updated system prompt section \"{}\":\n\n{}",
                    change.name,
                    render_section(&change.name, content)
                ),
                None => format!("Removed system prompt section \"{}\".", change.name),
            })
            .collect();
        parts.join("\n\n")
    }
}

fn render_section(name: &str, content: &str) -> String {
    if name == PREAMBLE {
        content.to_string()
    } else {
        format!("<{name}>\n{content}\n</{name}>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(environment: &str, policy: &str) -> SystemPrompt {
        SystemPrompt::new("Do the task.")
            .with_section("environment", environment)
            .with_section("command_policy", policy)
    }

    #[test]
    fn renders_the_preamble_then_tagged_sections() {
        assert_eq!(
            prompt("OS: linux", "").render(),
            "Do the task.\n\n<environment>\nOS: linux\n</environment>"
        );
    }

    #[test]
    fn diff_lists_changed_and_removed_sections_only() {
        let changes = prompt("t1", "grep").diff(&prompt("t2", ""));
        let summary: Vec<(&str, Option<&str>)> = changes
            .iter()
            .map(|change| (change.name.as_str(), change.content.as_deref()))
            .collect();
        assert_eq!(summary, [("environment", Some("t2")), ("command_policy", None)]);
    }

    #[test]
    fn applying_a_diff_reproduces_the_target() {
        let (old, new) = (prompt("t1", "grep"), prompt("t2", "kubectl"));
        let mut replayed = old.clone();
        replayed.apply(&old.diff(&new));
        assert_eq!(replayed, new);
    }

    #[test]
    fn updates_name_each_changed_section() {
        let update = SystemMessage {
            sections: vec![
                SectionChange {
                    name: "environment".into(),
                    content: Some("t2".into()),
                },
                SectionChange {
                    name: "command_policy".into(),
                    content: None,
                },
            ],
            timestamp: 0,
        };
        assert_eq!(
            update.render_update(),
            "Updated system prompt section \"environment\":\n\n<environment>\nt2\n</environment>\n\n\
             Removed system prompt section \"command_policy\"."
        );
    }
}
