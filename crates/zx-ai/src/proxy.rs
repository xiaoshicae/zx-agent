//! 程序自己的连接如何访问网络：经环境指定的代理、直连，或经配置给出的代理。agent
//! 运行的命令不在此列：它们看到的是原样的环境。

use std::fmt;
use std::net::IpAddr;

/// provider、MCP 客户端或聊天平台的连接如何访问网络。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Proxy {
    /// 经环境中的代理，按 HTTP 客户端读取的方式：`HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY` 与
    /// `NO_PROXY`。WebSocket 直连。
    #[default]
    FromEnvironment,
    /// 直连，不论环境怎么说。
    Direct,
    /// 经给出的代理，只用这些。
    Through(Proxies),
}

/// 配置给出的代理。显示时不带 URL，因为其中可能有密码。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Proxies {
    /// `http://` 与 `ws://` 目标的代理，写成 `http://[user:password@]host:port`。
    pub http: Option<String>,
    /// `https://` 与 `wss://` 目标的代理，经它建立隧道，写法相同。
    pub https: Option<String>,
    /// 直连的主机，每一项是一个或几个以逗号分隔的条目，写法与 `NO_PROXY` 相同：
    /// 名字覆盖它自己及其子域名，开头有没有 `.` 都一样；IP 地址覆盖它自己，CIDR 块（`10.0.0.0/8`）
    /// 覆盖其中的地址；`*` 覆盖所有主机。地址按目标的写法比较：不解析名字。
    pub no_proxy: Vec<String>,
}

impl Proxies {
    /// `host` 上 `scheme` 目标的代理，以 URL 表示：没有该 scheme 的代理或 `no_proxy`
    /// 覆盖该主机而直连时为 `None`。
    pub fn route(&self, scheme: &str, host: &str) -> Option<&str> {
        let proxy = match scheme {
            "http" | "ws" => self.http.as_deref(),
            "https" | "wss" => self.https.as_deref(),
            _ => None,
        }?;
        (!self.bypasses(host)).then_some(proxy)
    }

    /// `no_proxy` 是否覆盖 `host`，比较时不区分大小写，IPv6 地址不带方括号。
    fn bypasses(&self, host: &str) -> bool {
        let host = bare(host);
        let address = host.parse::<IpAddr>();
        self.no_proxy
            .iter()
            .flat_map(|entry| entry.split(','))
            .map(|entry| bare(entry.trim().trim_start_matches('.')))
            .any(|entry| match (&address, block(&entry)) {
                (Ok(address), Some((network, prefix))) => within(*address, network, prefix),
                _ => {
                    !entry.is_empty()
                        && (entry == "*"
                            || host == entry
                            || host
                                .strip_suffix(entry.as_str())
                                .is_some_and(|start| start.ends_with('.')))
                }
            })
    }
}

/// `entry` 为 CIDR 块（例如 `10.0.0.0/8`）时的网络与前缀长度。
fn block(entry: &str) -> Option<(IpAddr, u32)> {
    let (network, prefix) = entry.split_once('/')?;
    // 不能解析为块的条目按名字比较。
    let network: IpAddr = network.parse().ok()?;
    let prefix: u32 = prefix.parse().ok()?;
    let bits = if network.is_ipv4() { 32 } else { 128 };
    (prefix <= bits).then_some((network, prefix))
}

/// `address` 是否在网络为 `network`、前缀为 `prefix` 位的块中，前缀不超过地址的位宽。
fn within(address: IpAddr, network: IpAddr, prefix: u32) -> bool {
    match (address, network) {
        (IpAddr::V4(address), IpAddr::V4(network)) => {
            let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
            u32::from(address) & mask == u32::from(network) & mask
        }
        (IpAddr::V6(address), IpAddr::V6(network)) => {
            let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
            u128::from(address) & mask == u128::from(network) & mask
        }
        // IPv4 地址从不在 IPv6 块中，反之亦然。
        (IpAddr::V4(_), IpAddr::V6(_)) | (IpAddr::V6(_), IpAddr::V4(_)) => false,
    }
}

impl fmt::Debug for Proxies {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let given = |url: &Option<String>| if url.is_some() { "given" } else { "none" };
        formatter
            .debug_struct("Proxies")
            .field("http", &given(&self.http))
            .field("https", &given(&self.https))
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

/// 小写的 `host`，IPv6 地址去掉方括号。
fn bare(host: &str) -> String {
    host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxies(no_proxy: &[&str]) -> Proxies {
        Proxies {
            http: Some("http://plain.proxy:3128".into()),
            https: Some("http://user:pass@tunnel.proxy:3128".into()),
            no_proxy: no_proxy.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn each_scheme_goes_through_its_proxy() {
        let proxies = proxies(&[]);
        assert_eq!(proxies.route("http", "example.com"), Some("http://plain.proxy:3128"));
        assert_eq!(proxies.route("ws", "example.com"), Some("http://plain.proxy:3128"));
        assert_eq!(
            proxies.route("https", "example.com"),
            Some("http://user:pass@tunnel.proxy:3128")
        );
        assert_eq!(
            proxies.route("wss", "example.com"),
            Some("http://user:pass@tunnel.proxy:3128")
        );
        assert_eq!(proxies.route("ftp", "example.com"), None);
        let https_only = Proxies { http: None, ..proxies };
        assert_eq!(https_only.route("http", "example.com"), None);
    }

    #[test]
    fn the_hosts_of_no_proxy_go_directly_with_their_subdomains() {
        let proxies = proxies(&[
            "internal.example",
            ".svc.cluster.local",
            "10.0.0.1",
            "[::1]",
            "LocalHost",
        ]);
        for host in [
            "internal.example",
            "api.internal.example",
            "db.prod.svc.cluster.local",
            "10.0.0.1",
            "[::1]",
            "localhost",
        ] {
            assert_eq!(proxies.route("https", host), None, "{host}");
        }
        for host in ["notinternal.example", "example", "10.0.0.10", "cluster.local.evil"] {
            assert!(proxies.route("https", host).is_some(), "{host}");
        }
        assert_eq!(self::proxies(&["*"]).route("http", "anything"), None);
        // 空条目什么也不覆盖。
        assert!(self::proxies(&["", "."]).route("http", "example.").is_some());
    }

    #[test]
    fn an_entry_may_list_hosts_as_no_proxy_does_and_a_block_covers_its_addresses() {
        let proxies = proxies(&["localhost, .svc.cluster.local,10.0.0.0/8", "fd00::/8", "192.168.1.7/32"]);
        for host in [
            "localhost",
            "api.svc.cluster.local",
            "10.1.2.3",
            "[fd12::1]",
            "192.168.1.7",
        ] {
            assert_eq!(proxies.route("https", host), None, "{host}");
        }
        for host in ["11.0.0.1", "[fe80::1]", "192.168.1.8", "10.example.com"] {
            assert!(proxies.route("https", host).is_some(), "{host}");
        }
        assert_eq!(self::proxies(&["0.0.0.0/0"]).route("https", "8.8.8.8"), None);
        // 不是块：按名字比较，而地址都不是名字。
        assert!(self::proxies(&["10.0.0.0/33"]).route("https", "10.0.0.1").is_some());
    }

    #[test]
    fn debug_output_shows_whether_a_proxy_is_given_but_not_its_url() {
        let shown = format!("{:?}", proxies(&[]));
        assert!(!shown.contains("pass") && shown.contains("given"), "{shown}");
    }
}
