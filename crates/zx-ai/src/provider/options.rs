//! provider
//! 随每个请求记录的选项（[`Provider::provider_options`](crate::Provider::provider_options)），
//! 以及把它们读回，为请求审计重建请求体。

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 随每个请求记录的内容：哪种转换把会话记录变成了请求体，以及该转换的选项，并列在同一个对象里。
#[derive(Serialize)]
struct Record<'a, O> {
    format: &'a str,
    version: u32,
    #[serde(flatten)]
    options: &'a O,
}

/// 记录中指明的转换。与选项分开读取，因为选项可能拒绝它不认识的字段：对展平的值，serde
/// 做不到这一点。
#[derive(Deserialize)]
struct Conversion {
    format: String,
    version: u32,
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
    let conversion = Conversion::deserialize(recorded).map_err(|error| error.to_string())?;
    if conversion.format != format {
        return Err(format!(
            "request conversion format {:?} is not supported; only {format:?} can be replayed",
            conversion.format
        ));
    }
    if conversion.version != version {
        return Err(format!(
            "request conversion version {} is not supported; only version {version} can be replayed",
            conversion.version
        ));
    }
    let mut options = recorded.clone();
    if let Some(fields) = options.as_object_mut() {
        fields.remove("format");
        fields.remove("version");
    }
    serde_json::from_value(options).map_err(|error| error.to_string())
}
