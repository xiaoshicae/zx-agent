//! provider 的客户端（[`provider_client`]）、
//! 发送凭据的客户端跟随哪些重定向（[`same_origin_redirects`]），以及 HTTP
//! 客户端经过的代理（[`Proxy`]），供各 provider 以及程序的其他客户端使用：它的 MCP 服务器、
//! 聊天平台与追踪导出。

use std::time::Duration;

use zx_ai::{Proxies, Proxy};

/// 与服务端建立连接的最长等待。是固定值，不像 provider 的空闲超时那样可配置：
/// 服务端回应的快慢随模型与请求而变，建立连接的快慢则不会。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 一个请求最多跟随的重定向次数（rmcp: `MAX_REDIRECTS`）。
const MAX_REDIRECTS: usize = 10;

/// provider 的 HTTP 客户端：经 `proxy` 发送（[`with_proxy`]），在固定的超时内建立连接，并按
/// [`same_origin_redirects`] 跟随重定向。给出的代理被 [`check_proxy`] 拒绝或客户端无法构建时失败。
pub fn provider_client(proxy: &Proxy) -> anyhow::Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(same_origin_redirects());
    Ok(with_proxy(builder, proxy).map_err(anyhow::Error::msg)?.build()?)
}

/// 跟随指向同源的 307 与 308，最多 `MAX_REDIRECTS` 次，其他重定向原样作为回应返回：301、302 或 303
/// 会把请求变成不带请求体的 `GET`，而另一个源会拿到请求的凭据、配置的头部与请求体，reqwest
/// 只去掉其中一部分（rmcp: `same_origin_redirect_policy`）。
pub fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let keeps_body = matches!(
            attempt.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|original| original.origin() == attempt.url().origin());
        if !keeps_body || !same_origin {
            attempt.stop()
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(format!("more than {MAX_REDIRECTS} redirects"))
        } else {
            attempt.follow()
        }
    })
}

/// 经 `proxy` 发送的 `builder`。客户端默认使用环境中的代理；
/// 给出的代理会替换它们（有自己代理的客户端不读环境），并由 [`Proxies::route`] 决定每个请求的走向，
/// 与它决定程序自己建立的隧道一样。给出的代理被 [`check_proxy`] 拒绝时失败。
pub fn with_proxy(builder: reqwest::ClientBuilder, proxy: &Proxy) -> Result<reqwest::ClientBuilder, String> {
    Ok(match proxy {
        Proxy::FromEnvironment => builder,
        Proxy::Direct => builder.no_proxy(),
        Proxy::Through(proxies) => builder.proxy(routed(proxies)?),
    })
}

/// 经 `proxies` 发送的客户端所用的代理，由 [`Proxies::route`] 决定每个请求的走向，用于不由
/// [`with_proxy`] 构建的客户端，例如阻塞式的客户端。代理被 [`check_proxy`] 拒绝时失败；
/// 否则客户端会跳过这个代理而直连。
pub fn routed(proxies: &Proxies) -> Result<reqwest::Proxy, String> {
    for (scheme, url) in [("http", &proxies.http), ("https", &proxies.https)] {
        if let Some(url) = url {
            check_proxy(url).map_err(|error| format!("the proxy of {scheme}:// destinations {error}"))?;
        }
    }
    let proxies = proxies.clone();
    Ok(reqwest::Proxy::custom(move |url| {
        // 客户端发往的每个 URL 都有主机；空主机除了 `*` 不被 `no_proxy` 的任何条目覆盖。
        let host = url.host_str().unwrap_or_default();
        proxies.route(url.scheme(), host).map(str::to_string)
    }))
}

/// 检查代理的地址 `url`：`http://[user:password@]host[:port]`，后面除了 `/` 不能有别的。
/// 程序与代理之间用明文 HTTP，由代理为 `https://` 与 `wss://` 目标建立隧道。
/// 错误接在代理的名字之后，不引用 URL：其中可能有密码。
pub fn check_proxy(url: &str) -> Result<(), String> {
    // 没有 scheme 时，`host:port` 会被解析为以主机名为 scheme 的地址。
    if !url.contains("://") {
        return Err("must be the http:// URL of the proxy, as http://host:port".to_string());
    }
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("is not a URL: {error}"))?;
    if parsed.scheme() != "http" {
        return Err(format!(
            "must be an http:// URL of the proxy, not {}://",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("has no host".to_string());
    }
    if !matches!(parsed.path(), "" | "/") || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("must end with the host and port".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_is_an_http_url_of_a_host_and_port() {
        for url in [
            "http://proxy.internal:3128",
            "http://proxy.internal:3128/",
            "http://user:p%40ss@10.0.0.1:8080",
            "http://[::1]:3128",
            "http://proxy.internal",
        ] {
            assert_eq!(check_proxy(url), Ok(()), "{url}");
        }
        for (url, error) in [
            (
                "proxy.internal:3128",
                "must be the http:// URL of the proxy, as http://host:port",
            ),
            ("http://:3128", "is not a URL"),
            (
                "https://proxy.internal:3128",
                "must be an http:// URL of the proxy, not https://",
            ),
            ("socks5://proxy.internal:1080", "not socks5://"),
            ("http://proxy.internal:3128/path", "must end with the host and port"),
            ("http://proxy.internal:3128?a=b", "must end with the host and port"),
        ] {
            let found = check_proxy(url).unwrap_err();
            assert!(found.starts_with(error) || found.contains(error), "{url}: {found}");
        }
    }

    #[test]
    fn an_error_does_not_quote_the_password() {
        let error = with_proxy(
            reqwest::Client::builder(),
            &Proxy::Through(Proxies {
                https: Some("https://user:secret@proxy.internal".into()),
                ..Proxies::default()
            }),
        )
        .err()
        .unwrap();
        assert_eq!(
            error,
            "the proxy of https:// destinations must be an http:// URL of the proxy, not https://"
        );
    }
}
