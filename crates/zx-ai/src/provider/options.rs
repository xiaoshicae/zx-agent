//! provider 随每个请求记录的选项（[`Provider::provider_options`](crate::Provider::provider_options)），
//! 以及把它们读回，为请求审计重建请求体。

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// 随每个请求记录的内容：哪种转换把会话记录变成了请求体，以及该转换的选项，并列在同一个对象里。
#[derive(Serialize)]
struct Record<'a, O> {
    format: &'a str,
    version: u32,
    #[serde(flatten)]
    options: &'a O,
}

/// 随每个请求记录的 `options`：指明写出请求体的转换的 `format` 与 `version`，与 `options`
/// 的字段并列。选项不能序列化为 JSON 对象时失败。
pub fn record_options<O: Serialize>(format: &str, version: u32, options: &O) -> serde_json::Result<Value> {
    serde_json::to_value(Record {
        format,
        version,
        options,
    })
}

/// [`record_options`] 为 `version` 版本的转换 `format` 写出的 `recorded` 值中的选项。转换不同、
/// 版本不同或选项不被 `O` 接受时失败，而不是套用另一种转换。
pub fn recorded_options<O: DeserializeOwned>(format: &str, version: u32, recorded: &Value) -> Result<O, String> {
    let mut options = recorded.as_object().cloned().unwrap_or_default();
    // 先取走：选项可能拒绝它不认识的字段，而对展平的值，serde 做不到这一点。
    let named = [options.remove("format"), options.remove("version")].map(Option::unwrap_or_default);
    if named != [Value::from(format), Value::from(version)] {
        let [recorded_format, recorded_version] = named;
        return Err(format!(
            "request conversion {recorded_format} version {recorded_version} is not supported; \
             only {format:?} version {version} can be replayed"
        ));
    }
    serde_json::from_value(Value::Object(options)).map_err(|error| error.to_string())
}
