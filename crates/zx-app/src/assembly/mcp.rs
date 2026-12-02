//! The MCP servers of config.toml, connected once for every session of a process.

use std::sync::Arc;

use anyhow::Result;
use zx_agent::builtin::mcp::Server;
use zx_agent::tools::{Effects, Tool};

use crate::config::{Config, Credentials, McpServerSettings};

/// Connect the MCP servers of `config`, each within its own bound: their tools, in the order of
/// `[[mcp]]`, and a notice for each server, for the host to show: its tools, those it is
/// trusted to say only read marked, its protocol and its origin, without the token, the
/// headers or the URL's path.
///
/// Fails when a server cannot be reached in time or lacks a tool.
pub(super) async fn connect(config: &Config) -> Result<(Vec<Arc<dyn Tool>>, Vec<String>)> {
    // Each connection has its own bound, so the slowest server sets the startup time.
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

/// Whether the server of `settings` sends a credential: its token, or a header whose value is among
/// `credentials`, as that of a header that names a variable in config.toml is.
fn sends_credentials(settings: &McpServerSettings, credentials: &Credentials) -> bool {
    settings.token.is_some()
        || settings
            .headers
            .values()
            .any(|value| credentials.values.contains(value))
}
