//! The HTTP client a server's transport sends with: rmcp's own (`default_http_client`), which
//! takes no proxy, made again with the server's.

use zx_ai_http::client::{same_origin_redirects, with_proxy};

use crate::ai::Proxy;

/// The client of a server reached through `proxy`. It keeps no idle connection, which a
/// response not read to its end would stall, and follows redirects by
/// [`same_origin_redirects`], which keeps the session's ID and the configured headers from
/// another origin. Fails for a proxy that is not the `http://` URL of one.
pub(super) fn http_client(proxy: &Proxy) -> Result<reqwest::Client, String> {
    let builder = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(same_origin_redirects());
    with_proxy(builder, proxy)?
        .build()
        .map_err(|error| format!("cannot build the HTTP client: {error}"))
}
