//! The options a provider records with each request
//! ([`Provider::provider_options`](crate::Provider::provider_options)), and reading them back to
//! rebuild the request's body for the request audit.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What is recorded with each request: which conversion turned the transcript into a body,
/// then its options, side by side in one object.
#[derive(Serialize)]
struct Record<'a, O> {
    format: &'a str,
    version: u32,
    #[serde(flatten)]
    options: &'a O,
}

/// The conversion a record names. Read apart from the options, which may refuse a field they
/// do not know: serde cannot do that for a flattened value.
#[derive(Deserialize)]
struct Conversion {
    format: String,
    version: u32,
}

/// `options` as recorded with each request: `format` and `version`, which name the
/// conversion that writes the body, beside the fields of `options`. Fails for options that do
/// not serialize to a JSON object.
pub fn record_options<O: Serialize>(format: &str, version: u32, options: &O) -> serde_json::Result<Value> {
    serde_json::to_value(Record {
        format,
        version,
        options,
    })
}

/// The options of a `recorded` value that [`record_options`] wrote for the conversion
/// `format` at `version`. Fails for another conversion, any other version and options that
/// `O` does not take, rather than apply a different conversion.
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
