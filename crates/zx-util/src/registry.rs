//! 按名字登记的实现，供配置按名字选用：先是内置的，再是宿主添加的。

use std::collections::HashSet;
use std::sync::Arc;

/// `T` 的各个实现，各有一个名字，按登记顺序排列。
pub struct Registry<T: ?Sized> {
    /// 这些实现是什么，用于报错时称呼它们，例如 `provider`。
    what: &'static str,
    entries: Vec<(String, Arc<T>)>,
}

impl<T: ?Sized> Registry<T> {
    /// `what` 的登记表，内容为 `entries`，即若干 `(name, implementation)` 对。
    pub fn new(what: &'static str, entries: Vec<(String, Arc<T>)>) -> Self {
        Self { what, entries }
    }

    /// 以 `name` 登记 `entry`。名字已被占用时保留先登记的那个；由
    /// [`check_names`](Self::check_names) 报告。
    pub fn register(&mut self, name: &str, entry: Arc<T>) {
        self.entries.push((name.to_string(), entry));
    }

    /// 以 `name` 登记的实现。没有时失败，报错里列出已有的名字。
    pub fn get(&self, name: &str) -> Result<&Arc<T>, String> {
        match self.entries.iter().find(|(registered, _)| registered == name) {
            Some((_, entry)) => Ok(entry),
            None => {
                let names: Vec<&str> = self.entries.iter().map(|(name, _)| name.as_str()).collect();
                Err(format!(
                    "no {} is registered under the name {name:?}; use one of {}",
                    self.what,
                    names.join(", ")
                ))
            }
        }
    }

    /// 有两个实现登记在同一个名字下时失败。
    pub fn check_names(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        match self.entries.iter().find(|(name, _)| !seen.insert(name.as_str())) {
            Some((name, _)) => Err(format!(
                "more than one {} is registered under the name {name:?}",
                self.what
            )),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn colors() -> Registry<str> {
        Registry::new(
            "color",
            vec![
                ("red".to_string(), Arc::from("#f00")),
                ("blue".to_string(), Arc::from("#00f")),
            ],
        )
    }

    #[test]
    fn an_implementation_is_found_by_its_name_and_a_missing_one_names_those_there_are() {
        let mut registry = colors();
        registry.register("green", Arc::from("#0f0"));
        assert_eq!(registry.get("green").map(|entry| &**entry), Ok("#0f0"));
        assert_eq!(
            registry.get("pink").err().unwrap(),
            "no color is registered under the name \"pink\"; use one of red, blue, green"
        );
        assert_eq!(registry.check_names(), Ok(()));
    }

    #[test]
    fn a_name_registered_twice_keeps_its_first_entry_and_is_reported() {
        let mut registry = colors();
        registry.register("red", Arc::from("#e00"));
        assert_eq!(registry.get("red").map(|entry| &**entry), Ok("#f00"));
        assert_eq!(
            registry.check_names().err().unwrap(),
            "more than one color is registered under the name \"red\""
        );
    }
}
