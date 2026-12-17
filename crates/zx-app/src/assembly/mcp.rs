//! config.toml 中的 MCP 服务器，每个进程只连接一次，供所有会话使用。

use std::sync::Arc;

use anyhow::Result;
use zx_agent::builtin::mcp::Server;
use zx_agent::tools::{Effects, Tool};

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
        let offered = server.tools();
        let listed: Vec<String> = offered
            .iter()
            .map(|tool| match tool.effects() {
                Effects::ReadOnly => format!("{} (read-only)", tool.name()),
                Effects::SideEffects => tool.name().to_string(),
            })
            .collect();
        let origin = server.origin();
        let plain = if sends_credentials(settings, &config.credentials) && origin.starts_with("http://") {
            "; credentials are sent unencrypted"
        } else {
            ""
        };
        notices.push(format!(
            "[mcp] {}: {}; protocol {}; {origin}{plain}",
            settings.name,
            listed.join(", "),
            server.protocol_version()
        ));
        tools.extend(offered);
    }
    Ok((tools, notices))
}

/// `settings` 所指的服务器是否发送凭据：它的 token，或值在 `credentials` 中的请求头，例如在
/// config.toml 中引用变量的请求头。
fn sends_credentials(settings: &McpServerSettings, credentials: &Credentials) -> bool {
    settings.token.is_some()
        || settings
            .headers
            .values()
            .any(|value| credentials.values.contains(value))
}
