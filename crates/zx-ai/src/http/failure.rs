//! 服务端报告的失败（[`ErrorReport`]）：错误对象、文字，以及它要求的等待，按毫秒、秒或 HTTP
//! 日期读取（pi: provider-retry.ts）；以及连接的失败。状态码、错误码或措辞属于哪一种失败，
//! 由各 provider 判断。

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use zx_util::text::clip;

use crate::provider::Failure;
use crate::{HttpSettings, ProviderError, ProviderErrorKind};

/// 错误响应体只补充诊断细节；它占用的内存不应取决于服务端。
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

/// 失败消息最多保留服务端文字的多少个字符。
const MAX_ERROR_EXCERPT_CHARS: usize = 2000;

/// 服务端报告的失败：错误状态的响应、成功状态下的 JSON 响应体，或流中的一个事件。
/// 它属于哪一种失败、错误码是哪个字段，由各 provider 判断。
pub(crate) struct ErrorReport {
    /// 响应的错误状态；由成功状态的响应报告时为 `None`。
    pub(crate) status: Option<u16>,
    /// 错误对象；错误状态的响应体里没有时为 `Value::Null`。
    pub(crate) error: Value,
    /// 错误对象的 `message`，没有时为响应体或对象本身，取其开头部分。
    pub(crate) text: String,
    /// 响应要求的等待，单位毫秒。
    retry_after_ms: Option<u64>,
}

impl ErrorReport {
    /// `body`（响应体或流中的一个事件）里的错误对象所报告的失败，没有错误对象时为 `None`。
    pub(crate) fn in_body(body: &Value) -> Option<Self> {
        let error = body.get("error").filter(|error| !error.is_null())?.clone();
        let text = error["message"]
            .as_str()
            .map_or_else(|| error.to_string(), str::to_string);
        Some(Self {
            status: None,
            text: excerpt(&text),
            error,
            retry_after_ms: None,
        })
    }

    /// 没有以事件流回应的 `response` 所报告的失败。无法读取的响应体只是少了文字；成功状态的响应体里
    /// 没有错误对象时，说明服务端不会流式回应，这就是失败本身。
    pub(crate) async fn read(response: reqwest::Response, settings: &HttpSettings) -> Result<Self, Failure> {
        let status = response.status();
        let retry_after_ms = retry_after_ms(response.headers(), SystemTime::now());
        let bytes = diagnostic_body(response, settings).await;
        let body = String::from_utf8_lossy(&bytes);
        let report = serde_json::from_slice(&bytes).ok().as_ref().and_then(Self::in_body);
        if status.is_success() {
            return report.ok_or_else(|| {
                Failure::error(
                    ProviderErrorKind::Protocol,
                    format!(
                        "the server answered with JSON instead of an event stream; it may not support streaming: {}",
                        excerpt(&body)
                    ),
                )
            });
        }
        let error = report.map(|report| report.error).unwrap_or_default();
        Ok(Self {
            status: Some(status.as_u16()),
            text: excerpt(error["message"].as_str().unwrap_or(&body)),
            error,
            retry_after_ms,
        })
    }

    /// 这个报告属于 `kind`、错误码为 `code` 时的失败。
    pub(crate) fn into_failure(self, kind: ProviderErrorKind, code: Option<String>) -> Failure {
        let message = match self.status {
            Some(status) => format!("HTTP {status}: {}", self.text),
            None => format!("provider error: {}", self.text),
        };
        let provider_error = ProviderError {
            kind,
            status: self.status,
            code,
            retry_after_ms: self.retry_after_ms,
        };
        Failure::error(provider_error, message)
    }
}

/// 被 `error` 结束的 `operation`（请求或读流）的失败。地址只说明源：它的路径与查询可能含有凭据，
/// 例如网关的 token，而消息会进入会话，MCP 服务器的地址也是如此。
pub(crate) fn transport_failure(operation: &str, error: reqwest::Error) -> Failure {
    let kind = if error.is_timeout() {
        ProviderErrorKind::Timeout
    } else {
        ProviderErrorKind::Transport
    };
    let origin = error
        .url()
        .map(|url| format!(" ({})", url.origin().ascii_serialization()))
        .unwrap_or_default();
    let error = error.without_url();
    Failure::error(kind, format!("{operation}{origin}: {}", with_causes(&error)))
}

/// 服务端是否以 JSON 文档而不是事件流回应：网关可能在成功状态下放一个错误对象，忽略 `stream: true`
/// 的服务端会以 JSON 发送完整的回答。其他内容类型以及非文本的类型都按流读取，
/// 这样给流标了奇怪类型的服务端也能继续工作。
pub(crate) fn answers_json(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"))
}

/// 服务端文字的开头部分，用于失败消息。
fn excerpt(text: &str) -> String {
    clip(text.trim(), MAX_ERROR_EXCERPT_CHARS)
}

/// 只为说明失败而读取的响应体的开头部分，读取限于 `settings` 的空闲超时与字节上限之内。
/// 不能及时读完的响应体只是少了说明，所以按空读取。
async fn diagnostic_body(response: reqwest::Response, settings: &HttpSettings) -> Vec<u8> {
    let read = read_error_body(response, MAX_ERROR_BODY_BYTES.min(settings.max_response_bytes));
    match tokio::time::timeout(settings.idle_timeout, read).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) | Err(_) => Vec::new(),
    }
}

async fn read_error_body(mut response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, reqwest::Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let keep = chunk.len().min(max_bytes.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&chunk[..keep]);
        if bytes.len() == max_bytes {
            break;
        }
    }
    Ok(bytes)
}

/// 服务端要求的等待，单位毫秒：`retry-after-ms` 以毫秒计；否则 `retry-after` 以秒计（允许小数），
/// 或为 HTTP 日期（RFC 9110 的 IMF-fixdate，`Sun, 06 Nov 1994 08:49:37 GMT`），从 `now` 算起；
/// 已过去的日期等待为 0。无法读取的值为 `None`，等待交给本地的退避决定。
fn retry_after_ms(headers: &reqwest::header::HeaderMap, now: SystemTime) -> Option<u64> {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    if let Some(value) = text("retry-after-ms") {
        return value.parse::<f64>().ok().and_then(whole_milliseconds);
    }
    let value = text("retry-after")?;
    if let Ok(seconds) = value.parse::<f64>() {
        return whole_milliseconds(seconds * 1000.0);
    }
    let at = http_date_epoch_secs(value)?;
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(at.saturating_sub(now).saturating_mul(1000))
}

/// 有限、非负的 `value` 换算成的整毫秒数。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "guarded: finite and non-negative; a value beyond u64 saturates"
)]
fn whole_milliseconds(value: f64) -> Option<u64> {
    (value.is_finite() && value >= 0.0).then(|| value.round() as u64)
}

/// IMF-fixdate（`Sun, 06 Nov 1994 08:49:37 GMT`）自 Unix 纪元以来的秒数，
/// 这是服务端必须发送的唯一日期格式（RFC 9110 §5.6.7）；两种过时的格式不读。其中的数字宽度固定，
/// 年份为四位，这也使下面的运算远不会溢出。
fn http_date_epoch_secs(text: &str) -> Option<u64> {
    let mut parts = text.split_ascii_whitespace();
    let weekday = parts.next()?;
    let day = fixed_digits(parts.next()?, 2)?;
    let month = parts.next()?;
    let year = fixed_digits(parts.next()?, 4)?;
    let time = parts.next()?;
    let zone = parts.next()?;
    if parts.next().is_some() || !weekday.ends_with(',') || zone != "GMT" {
        return None;
    }
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|name| *name == month)?;
    let month = i64::try_from(month).ok()? + 1;
    let mut clock = time.split(':').map(|field| fixed_digits(field, 2));
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    if clock.next().is_some()
        || !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..61).contains(&second)
    {
        return None;
    }
    // 预推公历日期自 1970-01-01 以来的天数，按从 3 月 1 日开始的 400 年周期计算（Howard Hinnant 的
    // days_from_civil；zx-app 的 `builtin/calendar.rs` 有其逆运算）。
    let (year_from_march, month_from_march) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let cycle = year_from_march.div_euclid(400);
    let year_of_cycle = year_from_march - cycle * 400;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_cycle = year_of_cycle * 365 + year_of_cycle / 4 - year_of_cycle / 100 + day_of_year;
    let days = cycle * 146_097 + day_of_cycle - 719_468;
    u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).ok()
}

/// `text` 以恰好 `width` 个 ASCII 数字写出的数。
fn fixed_digits(text: &str, width: usize) -> Option<i64> {
    if text.len() != width {
        return None;
    }
    text.bytes().try_fold(0, |value: i64, byte| {
        byte.is_ascii_digit().then(|| value * 10 + i64::from(byte - b'0'))
    })
}

/// `error` 后接它的各层原因。库自己的消息常常省略原因，例如 "Connection refused"，
/// 而无人值守的运行正需要它来诊断。文字已经包含在内的原因跳过。
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use super::*;

    #[tokio::test]
    async fn a_failed_request_names_only_the_origin_of_its_address() {
        // 一个没有程序监听的端口，使连接被拒绝。
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let error = reqwest::Client::new()
            .get(format!(
                "http://user:pw@127.0.0.1:{port}/gateway/s3cret-token/v1?key=k3y"
            ))
            .send()
            .await
            .unwrap_err();

        let Failure::Error { error_message, .. } = transport_failure("request failed", error) else {
            panic!("a refused connection is a failed request");
        };

        assert!(
            error_message.starts_with(&format!("request failed (http://127.0.0.1:{port}): ")),
            "{error_message}"
        );
        for secret in ["s3cret", "k3y", "pw", "/gateway"] {
            assert!(!error_message.contains(secret), "{error_message}");
        }
    }

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);

    impl fmt::Display for Layer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1
                .as_deref()
                .map(|cause| cause as &(dyn std::error::Error + 'static))
        }
    }

    #[test]
    fn the_causes_follow_the_error_and_a_repeated_one_is_left_out() {
        let error = Layer(
            "request failed: connection refused",
            Some(Box::new(Layer(
                "connection refused",
                Some(Box::new(Layer("os error 61", None))),
            ))),
        );
        assert_eq!(with_causes(&error), "request failed: connection refused: os error 61");
        let refused = Layer("Connection refused", None);
        let connect = Layer("tcp connect error: Connection refused", Some(Box::new(refused)));
        let error = Layer("error sending request", Some(Box::new(connect)));
        assert_eq!(
            with_causes(&error),
            "error sending request: tcp connect error: Connection refused"
        );
    }

    #[test]
    fn retry_after_hints_are_read_as_milliseconds_seconds_or_a_date() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let now = UNIX_EPOCH + std::time::Duration::from_secs(784_111_777);
        let headers = |name: &str, value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
            headers
        };
        assert_eq!(retry_after_ms(&headers("retry-after-ms", "1500.4"), now), Some(1500));
        assert_eq!(retry_after_ms(&headers("retry-after", "2.5"), now), Some(2500));
        assert_eq!(retry_after_ms(&headers("retry-after", "7"), now), Some(7000));
        assert_eq!(
            retry_after_ms(&headers("retry-after", "Sun, 06 Nov 1994 08:49:47 GMT"), now),
            Some(10_000)
        );
        assert_eq!(
            retry_after_ms(&headers("retry-after", "Sun, 06 Nov 1994 08:49:27 GMT"), now),
            Some(0),
            "a date that passed is a wait of 0"
        );
        assert_eq!(retry_after_ms(&headers("retry-after", "soon"), now), None);
        assert_eq!(retry_after_ms(&headers("retry-after", "-3"), now), None);
        assert_eq!(retry_after_ms(&HeaderMap::new(), now), None);
        // retry-after-ms 优先于 retry-after。
        let mut both = headers("retry-after-ms", "250");
        both.insert("retry-after", HeaderValue::from_static("9"));
        assert_eq!(retry_after_ms(&both, now), Some(250));
    }

    #[test]
    fn http_dates_parse_to_epoch_seconds() {
        assert_eq!(http_date_epoch_secs("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(http_date_epoch_secs("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            http_date_epoch_secs("Tue, 29 Feb 2028 23:59:60 GMT"),
            Some(1_835_481_600)
        );
        for bad in [
            "Sun, 06 Nov 1994 08:49:37 PST",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Sun, 32 Nov 1994 08:49:37 GMT",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 24:00:00 GMT",
            "",
        ] {
            assert_eq!(http_date_epoch_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_date_whose_fields_are_not_of_their_fixed_widths_is_unreadable() {
        for bad in [
            // 足够遥远的将来，其秒数放不进 i64。
            "Sun, 06 Nov 99999999999999 08:49:37 GMT",
            "Sun, 06 Nov 994 08:49:37 GMT",
            "Sun, 06 Nov +994 08:49:37 GMT",
            "Sun, 6 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 8:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:037 GMT",
        ] {
            assert_eq!(http_date_epoch_secs(bad), None, "{bad}");
        }
    }
}
