//! 服务器的传输层发送请求所用的 HTTP 客户端：rmcp 自带的那个（`default_http_client`）不接受代理，
//! 这里用服务器的代理重新构建一个。

use zx_ai::http::client::{same_origin_redirects, with_proxy};

use crate::builtin::ai::Proxy;

/// 经 `proxy` 访问的服务器的客户端。它不保留空闲连接，因为没读完的响应会让空闲连接卡住；重定向按
/// [`same_origin_redirects`] 处理，不把会话 ID 与配置的头部带到别的源。代理不是 `http://` URL
/// 时失败。
pub(super) fn http_client(proxy: &Proxy) -> Result<reqwest::Client, String> {
    let builder = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(same_origin_redirects());
    with_proxy(builder, proxy)?
        .build()
        .map_err(|error| format!("cannot build the HTTP client: {error}"))
}
