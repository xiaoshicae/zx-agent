//! config.toml 中的 MCP 服务器，每个进程只连接一次，供所有会话使用。

use std::sync::Arc;

use anyhow::Result;
use zx_core::tools::{Effects, Tool};

use crate::builtin::mcp::Server;
use crate::config::{Config, Credentials, McpServerSettings};

/// 连接 `config` 中的 MCP 服务器，每个都有自己的时限：返回它们的工具（按 `[[mcp]]` 的顺序），
/// 以及每个服务器一条交给宿主显示的提示：它的工具（受信任声明只读的另加标记）、协议与来源，不含
/// token、请求头与 URL 的路径。
///
/// 服务器无法按时连上或缺少某个工具时失败。
pub(super) async fn connect(config: &Config) -> Result<(Vec<Arc<dyn Tool>>, Vec<String>)> {
    // 每个连接有自己的时限，所以启动时间由最慢的服务器决定。
    let connected = futures::future::join_all(config.mcp_servers().map(Server::connect)).await;
    let mut tools = Vec::new();
    let mut notices = Vec::new();
    for (settings, server) in config.mcp.iter().zip(connected) {
        let server = server.map_err(anyhow::Error::msg)?;
        let listed: Vec<String> = server
            .tools
            .iter()
            .map(|tool| match tool.effects() {
                Effects::ReadOnly => format!("{} (read-only)", tool.name()),
                Effects::SideEffects => tool.name().to_string(),
            })
            .collect();
        let origin = server.origin;
        let plain = if sends_credentials(settings, &config.credentials) && origin.starts_with("http://") {
            "; credentials are sent unencrypted"
        } else {
            ""
        };
        notices.push(format!(
            "[mcp] {}: {}; protocol {}; {origin}{plain}",
            settings.name,
            listed.join(", "),
            server.protocol_version
        ));
        tools.extend(server.tools);
    }
    Ok((tools, notices))
}

/// 向 `settings` 所指的服务器发送的请求是否带凭据：它的 token，或值在 `credentials` 中的地址或请求头，
/// 例如在 config.toml 中引用变量的。
fn sends_credentials(settings: &McpServerSettings, credentials: &Credentials) -> bool {
    settings.token.is_some()
        || settings
            .headers
            .values()
            .chain([&settings.url])
            .any(|value| credentials.values.contains(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_that_is_a_credential_is_sent_like_a_token_or_a_header() {
        let server = |keys: &str| -> McpServerSettings {
            toml::from_str(&format!(
                "name = 'm'\nurl = 'http://mcp.example/key/mcp'\ntools = ['t']\n{keys}"
            ))
            .unwrap()
        };
        let credentials = |value: &str| Credentials {
            variables: Vec::new(),
            values: vec![value.into()],
        };
        for (keys, credential) in [
            ("", "http://mcp.example/key/mcp"),
            ("token = 't'", "t"),
            ("headers = { X-Key = 'k' }", "k"),
        ] {
            assert!(sends_credentials(&server(keys), &credentials(credential)), "{keys}");
        }
        assert!(!sends_credentials(
            &server("headers = { X-Team = 'a' }"),
            &credentials("k")
        ));
    }
}
