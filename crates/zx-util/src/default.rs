//! 与类型默认值有关的辅助。

/// `value` 是否为其类型的默认值：供字段用
/// `#[serde(skip_serializing_if = "zx_util::default::is_default")]` 在取默认值时不写进记录，
/// 例如为零的计数或没有改过的设置。
pub fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}
