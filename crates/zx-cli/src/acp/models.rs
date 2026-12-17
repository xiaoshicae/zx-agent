//! config.toml 列出的模型（`[[models]]`）：模型选项提供的可选项，以及用量更新所对照的上下文窗口。

use std::collections::{BTreeMap, HashMap};

use zx_agent::ai::ModelMeta;

/// config.toml 列出的模型，按 ID 依次排列，已知时附上下文窗口。
pub(super) struct Models {
    windows: BTreeMap<String, Option<u64>>,
}

impl Models {
    /// `table` 中的模型，即应用从 config.toml 读到的那些。
    pub(super) fn new(table: &HashMap<String, ModelMeta>) -> Self {
        Self {
            windows: table
                .iter()
                .map(|(id, meta)| (id.clone(), meta.context_window))
                .collect(),
        }
    }

    /// 列出的模型的 ID，按顺序排列。
    pub(super) fn ids(&self) -> impl Iterator<Item = &str> {
        self.windows.keys().map(String::as_str)
    }

    /// config.toml 是否列出了 `model`。
    pub(super) fn lists(&self, model: &str) -> bool {
        self.windows.contains_key(model)
    }

    /// `model` 的上下文窗口，单位 token；config.toml 没有给出时为 `None`。
    pub(super) fn window(&self, model: &str) -> Option<u64> {
        self.windows.get(model).copied().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_are_listed_in_order_with_the_windows_config_gives() {
        let meta = |window| ModelMeta {
            context_window: window,
            ..ModelMeta::default()
        };
        let table = HashMap::from([("b".to_string(), meta(None)), ("a".to_string(), meta(Some(1000)))]);
        let models = Models::new(&table);
        assert_eq!(models.ids().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(models.window("a"), Some(1000));
        assert_eq!(models.window("b"), None);
        assert_eq!(models.window("c"), None);
        assert!(models.lists("b") && !models.lists("c"));
    }
}
