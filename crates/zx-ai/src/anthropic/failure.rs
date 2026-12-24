//! 请求在 Messages API 如何失败：按 API 的状态码、错误类型与措辞判断它报告的失败属于哪一种
//! （[`ProviderErrorKind`]）。内核只依据种类行事，所以 API 的错误类型只在这里出现，别处都不知道。

use crate::ProviderErrorKind;
use crate::http::failure::ErrorReport;
use crate::provider::Failure;

/// 请求超出模型上下文窗口的措辞，用于错误类型没有说明这一点的无效请求。
const OVERFLOW_TEXT: &[&str] = &[
    "prompt is too long",
    "context limit",
    "context window",
    "too many tokens",
];

/// 因组织的月度支出上限导致的 429 的 `error.details.error_code`：与限频不同，
/// 在恢复访问之前再请求也会失败。
const SPEND_CAP: &str = "enforced_spend_limit_reached";

/// `report` 所说的失败：错误码是错误对象的 `type`，达到支出上限时为拒绝访问。
pub(crate) fn failure(report: ErrorReport) -> Failure {
    let code = report.error["type"].as_str().map(str::to_string);
    let kind = if report.error["details"]["error_code"] == SPEND_CAP {
        ProviderErrorKind::AccessDenied
    } else {
        match report.status {
            Some(status) => of_status(status, code.as_deref(), &report.text),
            None => of_error(code.as_deref(), &report.text),
        }
    };
    report.into_failure(kind, code)
}

/// 响应的状态码所说明的失败种类，状态码本身说明不了时再看错误类型与措辞：529 即 API 过载，属于 5xx
/// 状态。
fn of_status(status: u16, code: Option<&str>, text: &str) -> ProviderErrorKind {
    match status {
        429 => ProviderErrorKind::RateLimited,
        408 => ProviderErrorKind::Timeout,
        401..=403 => ProviderErrorKind::AccessDenied,
        413 => ProviderErrorKind::ContextOverflow,
        500..=599 => ProviderErrorKind::Unavailable,
        _ => of_error(code, text),
    }
}

/// API 的错误类型所说明的种类，以及对模型过长的无效请求的措辞所说明的种类。
fn of_error(code: Option<&str>, text: &str) -> ProviderErrorKind {
    match code {
        Some("rate_limit_error") => ProviderErrorKind::RateLimited,
        Some("overloaded_error" | "api_error") => ProviderErrorKind::Unavailable,
        Some("timeout_error") => ProviderErrorKind::Timeout,
        Some("authentication_error" | "permission_error" | "billing_error") => ProviderErrorKind::AccessDenied,
        Some("request_too_large") => ProviderErrorKind::ContextOverflow,
        _ if says_overflow(text) => ProviderErrorKind::ContextOverflow,
        _ => ProviderErrorKind::Other,
    }
}

fn says_overflow(text: &str) -> bool {
    let text = text.to_lowercase();
    OVERFLOW_TEXT.iter().any(|phrase| text.contains(phrase))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn statuses_and_error_types_say_what_kind_of_failure_it_is() {
        use ProviderErrorKind::*;
        for (status, code, kind) in [
            (429, Some("rate_limit_error"), RateLimited),
            (529, Some("overloaded_error"), Unavailable),
            (500, Some("api_error"), Unavailable),
            (401, Some("authentication_error"), AccessDenied),
            (402, Some("billing_error"), AccessDenied),
            (403, Some("permission_error"), AccessDenied),
            (413, Some("request_too_large"), ContextOverflow),
            (404, Some("not_found_error"), Other),
            (400, Some("invalid_request_error"), Other),
        ] {
            assert_eq!(of_status(status, code, "x"), kind, "{status}");
        }
        assert_eq!(
            of_status(
                400,
                Some("invalid_request_error"),
                "prompt is too long: 215000 tokens > 200000 maximum"
            ),
            ContextOverflow
        );
        assert_eq!(of_error(Some("overloaded_error"), "Overloaded"), Unavailable);
        assert_eq!(of_error(None, "something else"), Other);
    }

    #[test]
    fn an_error_event_is_a_provider_failure_of_its_type() {
        let Failure::Error {
            provider_error,
            error_message,
        } = failure(
            ErrorReport::in_body(&json!({"error": {"type": "overloaded_error", "message": "Overloaded"}})).unwrap(),
        )
        else {
            panic!("expected an error");
        };
        assert_eq!(provider_error.kind, ProviderErrorKind::Unavailable);
        assert_eq!(provider_error.code.as_deref(), Some("overloaded_error"));
        assert_eq!(error_message, "provider error: Overloaded");
    }

    #[test]
    fn a_spend_cap_reported_in_the_stream_denies_access_like_one_in_a_status() {
        let event = json!({"error": {"type": "rate_limit_error", "details": {"error_code": SPEND_CAP}}});
        let Failure::Error { provider_error, .. } = failure(ErrorReport::in_body(&event).unwrap()) else {
            panic!("expected an error");
        };
        assert_eq!(provider_error.kind, ProviderErrorKind::AccessDenied);
    }
}
