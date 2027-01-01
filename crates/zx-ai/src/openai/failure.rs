//! 请求在 OpenAI 兼容的服务端如何失败：服务端报告的失败属于哪一种（[`ProviderErrorKind`]），由 HTTP
//! 状态码与错误码决定，它们决定不了时看错误的措辞（pi: packages/ai/src/utils/retry.ts 与
//! overflow.ts）。内核只依据种类行事，所以各服务的错误码与措辞只在这里出现，别处都不知道。

use serde_json::Value;

use crate::ProviderErrorKind;
use crate::http::failure::ErrorReport;
use crate::provider::Failure;

/// 说明请求对模型来说过长的措辞，用于没有错误码说明这一点的失败。只收通用的措辞，
/// 不为每个服务各收一条消息。
const OVERFLOW_TEXT: &[&str] = &[
    "context length",
    "context_length",
    "maximum context",
    "context window",
    "context_window",
    "context size",
    "prompt is too long",
    "prompt too long",
    "too many tokens",
];

/// 说明请求过长的错误码，出现在措辞里时也算。它不是任何更长的错误码的一部分，所以只认独立出现的：
/// `my_request_too_large_flag` 这样的参数名说明不了请求的大小（pi: `OVERFLOW_PATTERNS`）。
const OVERFLOW_CODE: &str = "request_too_large";

/// 需要有人处理的拒绝的措辞：凭据、权限与配额。
const ACCESS_TEXT: &[&str] = &[
    "401",
    "403",
    "unauthorized",
    "invalid api key",
    "invalid_api_key",
    "insufficient_quota",
    "billing",
];

/// 限频的措辞，包括节流。它也可能提到 token（"too many tokens, please wait"），
/// 所以从不当作上下文溢出。
const RATE_LIMIT_TEXT: &[&str] = &["429", "rate limit", "rate_limit", "too many requests", "throttl"];

/// 服务自己说超时了的措辞。
const TIMEOUT_TEXT: &[&str] = &["timed out"];

/// 服务暂时出错、过载或无法访问的措辞。网关的超时是网关的状态码 504，属于服务出错。
/// 只收说明失败的短语，而不是任何文字都可能含有的单词：单独的 "connection" 或 "temporarily"
/// 会把关于连接池的错误或被暂时停用的账户误当成重试可能越过的故障（pi:
/// `RETRYABLE_ERROR_PATTERNS`）。
const UNAVAILABLE_TEXT: &[&str] = &[
    "overloaded",
    "server_busy",
    "500",
    "502",
    "503",
    "504",
    "internal server error",
    "bad gateway",
    "service unavailable",
    "gateway timeout",
    "temporarily unavailable",
    "connection error",
    "connection_error",
    "connection refused",
    "connection reset",
    "connection lost",
    "connection closed",
    "network error",
];

/// `report` 所说的失败：错误码是错误对象的 `code`，没有时为它的 `type`。成功状态的响应或流中报告的错误，
/// 若以 HTTP 状态码作为 `code`（网关转述它背后服务的失败），先按那个状态判断。
pub(crate) fn failure(report: ErrorReport) -> Failure {
    let status_as_code = relayed_status(&report.error["code"]);
    let code = ["code", "type"]
        .into_iter()
        .find_map(|field| report.error[field].as_str().map(str::to_string))
        .or_else(|| status_as_code.map(|status| status.to_string()));
    let kind = match (report.status, status_as_code) {
        (Some(status), _) => of_status(status, code.as_deref(), &report.text),
        (None, Some(status)) => match of_status(status, code.as_deref(), &report.text) {
            // 状态说明不了，不等于错误码与措辞也说明不了。
            ProviderErrorKind::Other => of_error(code.as_deref(), &report.text),
            kind => kind,
        },
        (None, None) => of_error(code.as_deref(), &report.text),
    };
    report.into_failure(kind, code)
}

/// 错误码 `code` 所写的 HTTP 错误状态，数字或写成文字的都认；不是错误状态时为 `None`。
fn relayed_status(code: &Value) -> Option<u16> {
    let number = code.as_u64().or_else(|| code.as_str()?.parse().ok())?;
    u16::try_from(number).ok().filter(|status| (400..=599).contains(status))
}

/// 错误状态为 `status`、错误码为 `code`、响应体为 `text` 的响应属于哪一种失败。请求对模型过长、
/// 凭据或配额被拒可以由状态码说明，也可以由错误码说明；其余由状态码决定。状态码说明不了时
/// （如 400）才看措辞：别的失败与请求的大小无关，不论措辞里提到什么。
fn of_status(status: u16, code: Option<&str>, text: &str) -> ProviderErrorKind {
    use ProviderErrorKind::{AccessDenied, ContextOverflow, Other, RateLimited, Timeout, Unavailable};
    match (status, code.and_then(of_code)) {
        (413, _) | (_, Some(ContextOverflow)) => ContextOverflow,
        (401 | 403, _) | (_, Some(AccessDenied)) => AccessDenied,
        (408, _) => Timeout,
        (429, _) => RateLimited,
        (500..=599, _) => Unavailable,
        _ if says_overflow(&text.to_lowercase()) => ContextOverflow,
        _ => Other,
    }
}

/// 错误对象（在成功状态下的响应体中或在流中）报告的是哪一种失败：错误码已知时看 `code` 怎么说，
/// 否则看措辞 `text` 怎么说。
fn of_error(code: Option<&str>, text: &str) -> ProviderErrorKind {
    match code.and_then(of_code) {
        Some(kind) => kind,
        // 未知的错误码说明不了任何一种。
        None => of_wording(&text.to_lowercase()),
    }
}

/// 服务以 `reason`（不是回答应有的结束原因）结束的响应属于哪一种失败。指明溢出的原因就是溢出，
/// 因为有些服务这样结束对放不下的请求的响应（`model_context_window_exceeded`）；
/// `error` 只说明服务自己中途出错（如网关背后的服务断开），与请求无关，所以可以重试（pi:
/// `RETRYABLE_PROVIDER_ERROR_PATTERN`）；其他任何原因都是拒绝，不论叫什么，这样它们都不会被重试。
pub(crate) fn of_finish_reason(reason: &str) -> ProviderErrorKind {
    if says_overflow(&reason.to_lowercase()) {
        ProviderErrorKind::ContextOverflow
    } else if reason == "error" {
        ProviderErrorKind::Unavailable
    } else {
        ProviderErrorKind::Refused
    }
}

/// 错误码 `code` 所说明的种类，仅限能说明种类的错误码。这里是错误码，不是厂商名字：
/// 任何服务都可能使用它们。
fn of_code(code: &str) -> Option<ProviderErrorKind> {
    let kind = match code.to_ascii_lowercase().as_str() {
        "context_length_exceeded" | "model_context_window_exceeded" | "request_too_large" => {
            ProviderErrorKind::ContextOverflow
        }
        "insufficient_quota"
        | "billing_hard_limit_reached"
        | "invalid_api_key"
        | "authentication_error"
        | "permission_error" => ProviderErrorKind::AccessDenied,
        "rate_limit_exceeded" | "rate_limit_error" => ProviderErrorKind::RateLimited,
        "server_error" | "internal_error" | "overloaded_error" | "server_busy" => ProviderErrorKind::Unavailable,
        "timeout" => ProviderErrorKind::Timeout,
        _ => return None,
    };
    Some(kind)
}

/// 错误的小写措辞 `text` 所说明的种类：先看溢出，然后依次是凭据、权限或配额被拒，限频，超时，
/// 服务不可用。
fn of_wording(text: &str) -> ProviderErrorKind {
    if says_overflow(text) {
        ProviderErrorKind::ContextOverflow
    } else if mentions_any(text, ACCESS_TEXT) {
        ProviderErrorKind::AccessDenied
    } else if mentions_any(text, RATE_LIMIT_TEXT) {
        ProviderErrorKind::RateLimited
    } else if mentions_any(text, TIMEOUT_TEXT) {
        ProviderErrorKind::Timeout
    } else if mentions_any(text, UNAVAILABLE_TEXT) {
        ProviderErrorKind::Unavailable
    } else {
        ProviderErrorKind::Other
    }
}

/// 小写的 `text` 是否说明请求对模型过长：含有某个溢出短语或 [`OVERFLOW_CODE`]，且没有限频的措辞。
fn says_overflow(text: &str) -> bool {
    let in_identifier = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !mentions_any(text, RATE_LIMIT_TEXT)
        && (mentions_any(text, OVERFLOW_TEXT) || stands_alone(text, OVERFLOW_CODE, in_identifier))
}

/// 小写的 `text` 是否提到 `patterns` 之一，由 [`mentions`] 判断。
fn mentions_any(text: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| mentions(text, pattern))
}

/// `text` 是否包含 `pattern`。数字必须独立出现，紧挨的前后不能是字母或数字，这样状态码不会匹配到
/// `9d500a1b` 这类请求 id 里面。
fn mentions(text: &str, pattern: &str) -> bool {
    if !pattern.bytes().all(|byte| byte.is_ascii_digit()) {
        return text.contains(pattern);
    }
    stands_alone(text, pattern, |c| c.is_ascii_alphanumeric())
}

/// `text` 是否有一处 `pattern`，紧挨的前后都不是 `joins` 认作同一个词的字符。
fn stands_alone(text: &str, pattern: &str, joins: impl Fn(char) -> bool) -> bool {
    text.match_indices(pattern).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + pattern.len()..].chars().next();
        ![before, after].into_iter().flatten().any(&joins)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn status_codes_in_wording_match_only_as_whole_numbers() {
        // 请求 id 是十六进制字符串，可能含有 "500" 或 "401" 这样的数字。
        assert_eq!(
            of_error(None, "HTTP 400: unknown model (request_id: 9d500a1b-0c2e)"),
            ProviderErrorKind::Other
        );
        assert_eq!(
            of_error(None, "HTTP 503: busy (request_id: 1401ab-77)"),
            ProviderErrorKind::Unavailable
        );
    }

    #[test]
    fn the_status_and_the_error_code_decide_over_the_wording() {
        let text = "request_id: 401; billing service connection";
        assert_eq!(of_status(503, None, text), ProviderErrorKind::Unavailable);
        assert_eq!(of_status(400, None, text), ProviderErrorKind::Other);
        assert_eq!(
            of_status(429, Some("insufficient_quota"), text),
            ProviderErrorKind::AccessDenied
        );
        assert_eq!(of_status(429, None, "slow down"), ProviderErrorKind::RateLimited);
        assert_eq!(of_status(408, None, "slow down"), ProviderErrorKind::Timeout);
        assert_eq!(of_status(401, None, "bad key"), ProviderErrorKind::AccessDenied);
    }

    #[test]
    fn a_status_written_as_the_error_code_decides_where_the_response_has_no_error_status() {
        let failed = |error: Value| {
            let report = ErrorReport::in_body(&json!({ "error": error })).unwrap();
            match failure(report) {
                Failure::Error { provider_error, .. } => (provider_error.kind, provider_error.code),
                other @ Failure::Aborted => panic!("not an error: {other:?}"),
            }
        };
        let code = |code: &str| Some(code.to_string());
        // 措辞什么都说明不了，只有状态说明是网关背后的服务出错。
        let message = "Provider returned error";
        assert_eq!(
            failed(json!({"code": 502, "message": message})),
            (ProviderErrorKind::Unavailable, code("502"))
        );
        assert_eq!(
            failed(json!({"code": "429", "message": message})),
            (ProviderErrorKind::RateLimited, code("429"))
        );
        // `type` 比数字具体，记下的是它；归类仍看状态。
        assert_eq!(
            failed(json!({"code": 503, "type": "upstream_error", "message": message})),
            (ProviderErrorKind::Unavailable, code("upstream_error"))
        );
        // 400 说明不了什么，由措辞决定。
        assert_eq!(
            failed(json!({"code": 400, "message": "prompt is too long"})).0,
            ProviderErrorKind::ContextOverflow
        );
        assert_eq!(
            failed(json!({"code": 400, "message": "overloaded"})).0,
            ProviderErrorKind::Unavailable
        );
        // 不是 HTTP 错误状态的数字什么也说明不了。
        assert_eq!(
            failed(json!({"code": 1002, "message": message})),
            (ProviderErrorKind::Other, None)
        );
    }

    #[test]
    fn an_access_denied_code_wins_over_overflow_wording() {
        let text = "your plan does not include this context window";
        assert_eq!(
            of_status(400, Some("insufficient_quota"), text),
            ProviderErrorKind::AccessDenied
        );
        assert_eq!(of_status(400, None, text), ProviderErrorKind::ContextOverflow);
    }

    #[test]
    fn wording_without_a_code_is_an_outage_only_where_it_names_one() {
        for text in [
            "upstream connection error",
            "Connection reset by peer",
            "The service is temporarily unavailable",
        ] {
            assert_eq!(
                of_error(None, &text.to_lowercase()),
                ProviderErrorKind::Unavailable,
                "{text}"
            );
        }
        for text in [
            "your request mentions connection pooling",
            "this key is temporarily disabled",
        ] {
            assert_eq!(of_error(None, text), ProviderErrorKind::Other, "{text}");
        }
    }

    #[test]
    fn an_unknown_error_code_leaves_the_kind_to_the_wording() {
        assert_eq!(
            of_error(Some("server_overloaded"), "overloaded"),
            ProviderErrorKind::Unavailable
        );
        assert_eq!(
            of_error(Some("server_overloaded"), "unknown model"),
            ProviderErrorKind::Other
        );
        assert_eq!(
            of_error(Some("server_busy"), "unknown model"),
            ProviderErrorKind::Unavailable,
            "a known code decides"
        );
        assert_eq!(
            of_error(Some("invalid_api_key"), "overloaded"),
            ProviderErrorKind::AccessDenied,
            "so does one that someone has to fix"
        );
        assert_eq!(
            of_error(Some("context_length_exceeded"), "overloaded"),
            ProviderErrorKind::ContextOverflow
        );
    }

    #[test]
    fn overflow_is_recognized_by_status_and_code() {
        assert_eq!(
            of_status(413, None, "Payload Too Large"),
            ProviderErrorKind::ContextOverflow
        );
        assert_eq!(
            of_status(400, Some("context_length_exceeded"), "bad request"),
            ProviderErrorKind::ContextOverflow
        );
        assert_eq!(
            of_error(Some("Model_Context_Window_Exceeded"), "the stream failed"),
            ProviderErrorKind::ContextOverflow
        );
    }

    #[test]
    fn overflow_is_recognized_by_generic_wording_without_a_code() {
        for text in [
            "This model's maximum context length is 65536 tokens",
            "Your input exceeds the context window of this model",
            "prompt is too long: 213462 tokens > 200000 maximum",
            "the request exceeds the available context size",
        ] {
            assert_eq!(of_status(400, None, text), ProviderErrorKind::ContextOverflow, "{text}");
            assert_eq!(of_error(None, text), ProviderErrorKind::ContextOverflow, "{text}");
        }
        assert_eq!(
            of_status(413, None, "request entity too large"),
            ProviderErrorKind::ContextOverflow
        );
        assert_eq!(
            of_status(400, None, "too many tokens in the prompt"),
            ProviderErrorKind::ContextOverflow
        );
    }

    #[test]
    fn throttling_and_other_failures_are_not_overflow() {
        // 节流可能提到 token，而服务端错误与请求的大小无关。
        assert_eq!(
            of_status(429, None, "too many tokens, please wait"),
            ProviderErrorKind::RateLimited
        );
        for text in [
            "ThrottlingException: rate limit, too many tokens",
            "ThrottlingException: too many tokens",
        ] {
            assert_eq!(of_error(None, text), ProviderErrorKind::RateLimited, "{text}");
        }
        assert_eq!(
            of_status(503, None, "maximum context of the queue"),
            ProviderErrorKind::Unavailable
        );
        assert_eq!(
            of_status(400, Some("invalid_request_error"), "unknown model"),
            ProviderErrorKind::Other
        );
    }

    #[test]
    fn classifies_errors_by_their_wording() {
        for (text, kind) in [
            (
                "The service is unavailable: service unavailable",
                ProviderErrorKind::Unavailable,
            ),
            ("overloaded_error", ProviderErrorKind::Unavailable),
            ("The upstream request timed out", ProviderErrorKind::Timeout),
            ("Too many requests, slow down", ProviderErrorKind::RateLimited),
            ("Invalid API key provided", ProviderErrorKind::AccessDenied),
            (
                "You exceeded your current quota: insufficient_quota",
                ProviderErrorKind::AccessDenied,
            ),
            ("context_length_exceeded", ProviderErrorKind::ContextOverflow),
        ] {
            assert_eq!(of_error(None, text), kind, "{text}");
        }
    }

    #[test]
    fn a_failed_request_is_not_taken_for_an_unavailable_service() {
        // 本客户端描述自身失败所用的词，说明不了服务端的错误。
        assert_eq!(
            of_error(None, "Request failed validation: unknown parameter"),
            ProviderErrorKind::Other
        );
    }

    #[test]
    fn an_overflow_code_inside_a_longer_identifier_says_nothing() {
        for text in [
            "unknown parameter: my_plugin_request_too_large_flag",
            "unknown parameter: request_too_large_2",
            "unknown parameter: xrequest_too_large",
        ] {
            assert_eq!(of_status(400, None, text), ProviderErrorKind::Other, "{text}");
        }
        for text in [
            "request_too_large",
            r#"{"type":"request_too_large"}"#,
            "error: request_too_large.",
        ] {
            assert_eq!(of_status(400, None, text), ProviderErrorKind::ContextOverflow, "{text}");
        }
    }

    #[test]
    fn an_overflow_is_never_taken_for_a_transient_failure_whatever_else_the_error_says() {
        // 每个溢出短语与错误码都算溢出，包括只有溢出表才认识的那些：
        // 旁边出现的暂时性短语不会让它变成暂时性失败。
        for text in [
            "Internal server error: your input exceeds the context window of this model",
            "Service unavailable: prompt is too long for the model",
            "Bad gateway: request_too_large",
        ] {
            assert_eq!(of_error(None, text), ProviderErrorKind::ContextOverflow, "{text}");
        }
        for code in ["model_context_window_exceeded", "request_too_large"] {
            assert_eq!(
                of_status(500, Some(code), "rejected"),
                ProviderErrorKind::ContextOverflow,
                "{code}"
            );
        }
    }

    #[test]
    fn a_finish_reason_is_a_refusal_unless_it_names_an_overflow_or_a_broken_upstream() {
        assert_eq!(of_finish_reason("error"), ProviderErrorKind::Unavailable);
        for reason in [
            "content_filter",
            "network_error",
            "timeout",
            "rate_limit_exceeded",
            "server_error",
        ] {
            assert_eq!(of_finish_reason(reason), ProviderErrorKind::Refused, "{reason}");
        }
        assert_eq!(
            of_finish_reason("model_context_window_exceeded"),
            ProviderErrorKind::ContextOverflow
        );
    }
}
