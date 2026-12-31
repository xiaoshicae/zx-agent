//! 外部 MCP 服务器的客户端，只列出和调用它们的工具，经由 Streamable HTTP。
//! 服务器以及模型能得到其中哪些工具，来自配置；调用能否运行由宿主的策略决定，而不是由服务器决定：
//! 它的工具注解只是提示，除非宿主信任它的只读注解（[`ServerConfig::trust_read_only`]）。
//!
//! 服务器暂时宕机，或重启后丢失了会话，在它恢复应答后可以继续调用：其间的调用会失败；
//! 服务器表示会话已不存在时（HTTP 404），rmcp 会开一个新会话并重发请求。工具只在连接时列出一次。
//!
//! [`Server`] 提供它的工具（[`Server::tools`](Server#structfield.tools)），供 agent 的
//! [`AgentConfig::tools`](zx_core::AgentConfig::tools) 使用。
//!
//! - `config`：一个服务器的设置，以及连接之前对它的检查
//! - `http`：服务器的传输层用来发送请求的 HTTP 客户端，经由它的代理
//! - `progress`：调用期间的进度通知，分送给各自的调用
//! - `tool`：服务器的一个工具：调用、放弃与结果的转换

mod config;
mod http;
mod progress;
mod tool;

use std::sync::Arc;

use rmcp::model::ProtocolVersion;
use rmcp::service::{RunningService, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientLifecycleMode, RoleClient, serve_client_with_lifecycle};
use serde_json::Value;
use zx_core::tools::{Effects, Tool};
use zx_util::text::prefix_noted;

use self::config::Checked;
pub use self::config::{DEFAULT_CALL_TIMEOUT, DEFAULT_CONNECT_TIMEOUT, MAX_TOOL_NAME_CHARS, ServerConfig};
use self::http::http_client;
use self::progress::Handler;
use self::tool::McpTool;

/// 工具描述随每次请求发送，且由服务器编写，所以截到这个大小。
const MAX_DESCRIPTION_BYTES: usize = 4 * 1024;

/// 与服务器的连接；它的工具共用同一个。
type Client = RunningService<RoleClient, Handler>;

/// 已连接的 MCP 服务器，以及从中取用的工具。
pub struct Server {
    /// 服务器 URL 的协议、主机与端口，例如 `https://mcp.example.com`：这是它可以显示的部分，
    /// 因为用户、路径或查询中可能含有凭据。
    pub origin: String,
    /// 与服务器商定的协议版本，例如 `2026-07-28`。
    pub protocol_version: String,
    /// 配置的工具，按配置顺序，供 agent 提供给模型。它们共享连接，只要还保留着其中任何一个，
    /// 连接就保持打开。
    pub tools: Vec<Arc<dyn Tool>>,
}

impl Server {
    /// 连接、商定协议版本、列出服务器的工具并保留配置的那些。先向服务器请求 `server/discover`（协议
    /// 2026-07-28），如果它像旧服务器那样应答，再走 `initialize` 握手（2025-11-25）。
    ///
    /// 错误（每个都写出服务器）：[`ServerConfig::validate`] 拒绝的设置、在 `connect_timeout`
    /// 内没有应答、协议或传输层失败，以及服务器不提供某个配置的工具。token、请求头的值以及 URL
    /// 的用户、路径与查询从不出现在错误中。
    pub async fn connect(config: ServerConfig) -> Result<Self, String> {
        let checked = config.check()?;
        let (client, listed) = connect_and_list(&config, &checked).await?;
        // 完成的握手或发现会记录服务器的信息，所以预计用不到这个空的后备值；它只影响报告的内容。
        let protocol_version = client
            .peer_info()
            .map(|info| info.protocol_version.to_string())
            .unwrap_or_default();
        Self::with_tools(&config, checked, protocol_version, &listed, &Arc::new(client))
    }

    /// 在它 `listed` 的工具中挑出配置的工具，作为给模型的工具；模型用 `checked` 中的名字调用它们，
    /// 每个配置的工具一个。
    fn with_tools(
        config: &ServerConfig,
        checked: Checked,
        protocol_version: String,
        listed: &[rmcp::model::Tool],
        client: &Arc<Client>,
    ) -> Result<Self, String> {
        let server = config.name.as_str();
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for (remote, name) in config.tools.iter().zip(&checked.names) {
            let Some(offered) = listed.iter().find(|tool| tool.name.as_ref() == remote.as_str()) else {
                let offered: Vec<&str> = listed.iter().map(|tool| tool.name.as_ref()).collect();
                return Err(fault(
                    server,
                    format!("it has no tool named {remote:?}; it offers: {}", offered.join(", ")),
                ));
            };
            let read_only = offered
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.read_only_hint);
            tools.push(Arc::new(McpTool {
                name: name.clone(),
                description: description(offered.description.as_deref()),
                parameters: Value::Object(offered.input_schema.as_ref().clone()),
                remote: remote.clone(),
                server: server.to_string(),
                address: checked.address.clone(),
                client: Arc::clone(client),
                timeout: config.call_timeout,
                effects: if config.trust_read_only && read_only == Some(true) {
                    Effects::ReadOnly
                } else {
                    Effects::SideEffects
                },
            }));
        }
        Ok(Self {
            origin: checked.address.origin,
            protocol_version,
            tools,
        })
    }
}

/// `server` 的错误，服务器名写在最前面，这样每条消息都说明是哪个服务器失败了。
fn fault(server: &str, message: impl std::fmt::Display) -> String {
    format!("MCP server {server}: {message}")
}

/// 请求出了什么问题：传输层自己的错误去掉 rmcp 的包装（包装里会写出它的内部类型），其他错误按 rmcp
/// 的写法。
fn service_error(error: &ServiceError) -> String {
    match error {
        ServiceError::TransportSend(sent) => sent.error.to_string(),
        other => other.to_string(),
    }
}

/// 在服务器的连接超时内连接它，每次请求都发送 `checked` 中的请求头，并列出它的工具。
async fn connect_and_list(
    config: &ServerConfig,
    checked: &Checked,
) -> Result<(Client, Vec<rmcp::model::Tool>), String> {
    let server = config.name.as_str();
    // 服务器应答 404 时（丢失会话后它就会这样），rmcp 会开一个新会话并重发请求
    // （`reinit_on_expired_session`，默认开启）。
    let mut transport_config =
        StreamableHttpClientTransportConfig::with_uri(config.url.as_str()).custom_headers(checked.headers.clone());
    if let Some(token) = &config.token {
        transport_config = transport_config.auth_header(token.as_str());
    }
    let http = http_client(&config.proxy).map_err(|error| fault(server, error))?;
    let transport = StreamableHttpClientTransport::with_client(http, transport_config);
    let lifecycle = ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::LATEST],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    };
    let connecting = async {
        let client = serve_client_with_lifecycle(Handler::default(), transport, lifecycle)
            .await
            .map_err(|error| error.to_string())?;
        let listed = client.list_all_tools().await.map_err(|error| service_error(&error))?;
        Ok::<_, String>((client, listed))
    };
    match tokio::time::timeout(config.connect_timeout, connecting).await {
        Ok(Ok(connected)) => Ok(connected),
        Ok(Err(error)) => Err(fault(server, checked.address.hide(&error))),
        Err(_) => Err(fault(server, format!("no answer within {:?}", config.connect_timeout))),
    }
}

/// 给模型的工具描述，截到 `MAX_DESCRIPTION_BYTES`；服务器可以不提供描述。
fn description(offered: Option<&str>) -> String {
    prefix_noted(offered.unwrap_or_default(), MAX_DESCRIPTION_BYTES, |_, _| {
        " [description truncated]".to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_descriptions_are_cut_and_a_missing_one_is_empty() {
        assert_eq!(description(Some("short")), "short");
        assert_eq!(description(None), "");
        let cut = description(Some(&"界".repeat(MAX_DESCRIPTION_BYTES)));
        assert!(
            cut.ends_with("界 [description truncated]"),
            "{}",
            &cut[cut.len() - 40..]
        );
        assert!(cut.len() <= MAX_DESCRIPTION_BYTES + " [description truncated]".len());
    }
}
