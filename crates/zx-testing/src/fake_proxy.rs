//! 本机上的 HTTP 代理：把以绝对 URL 写出的请求转发给 URL 指明的服务器，对 `CONNECT`
//! 打开隧道并双向转发；记录每个客户端要求了什么，以及它发送的凭据。

use std::sync::{Arc, Mutex};

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use crate::http::{Request, read_request};

/// 客户端向代理要求的内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyRequest {
    /// `CONNECT host:port`，或代理转发的请求的方法与绝对 URL。
    pub line: String,
    /// 客户端发送的 `Proxy-Authorization`。
    pub authorization: Option<String>,
}

/// 运行中的代理，直到测试的运行时结束。
pub struct FakeProxy {
    /// 它监听的地址，`127.0.0.1:<port>`。
    pub address: String,
    asked: Arc<Mutex<Vec<ProxyRequest>>>,
}

impl FakeProxy {
    /// 开始监听。
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        // 随测试的运行时一起结束，它服务的连接也一样。
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(serve(client, log.clone()));
            }
        });
        Self { address, asked }
    }

    /// 它的 URL：`http://`，给出 `user_info`（`user:password`，按 URL 的写法转义）时放在地址之前。
    pub fn url(&self, user_info: Option<&str>) -> String {
        match user_info {
            Some(user_info) => format!("http://{user_info}@{}", self.address),
            None => format!("http://{}", self.address),
        }
    }

    /// 到目前为止各客户端要求的内容，按顺序排列。
    pub fn asked(&self) -> Vec<ProxyRequest> {
        self.asked.lock().unwrap().clone()
    }
}

/// 服务一个客户端：记录它的请求，然后建立隧道或转发。
async fn serve(mut client: TcpStream, asked: Arc<Mutex<Vec<ProxyRequest>>>) {
    let Some(request) = read_request(&mut client).await else {
        return;
    };
    asked.lock().unwrap().push(ProxyRequest {
        line: format!("{} {}", request.method, request.path),
        authorization: request.header("proxy-authorization").map(str::to_string),
    });
    let (destination, head) = if request.method == "CONNECT" {
        (request.path.clone(), None)
    } else {
        let (destination, head) = origin_form(&request);
        (destination, Some(head))
    };
    let Ok(mut server) = TcpStream::connect(destination.as_str()).await else {
        // 客户端可能已经离开。
        client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await.ok();
        return;
    };
    match head {
        None => client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await
            .unwrap(),
        Some(head) => {
            server.write_all(&head).await.unwrap();
            server.write_all(&request.body).await.unwrap();
        }
    }
    // 任一方关闭时结束。
    tokio::io::copy_bidirectional(&mut client, &mut server).await.ok();
}

/// 带绝对 URL 的请求要发往的服务器 `host:port`，以及那个服务器接收的请求头部：只有路径，
/// 不含发给代理的请求头。
fn origin_form(request: &Request) -> (String, Vec<u8>) {
    let rest = request.path.strip_prefix("http://").unwrap();
    let (destination, path) = match rest.split_once('/') {
        Some((destination, path)) => (destination, format!("/{path}")),
        None => (rest, "/".to_string()),
    };
    let mut head = format!("{} {path} HTTP/1.1\r\n", request.method);
    for (name, value) in request.headers() {
        if !name.to_ascii_lowercase().starts_with("proxy-") {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    head.push_str("\r\n");
    (destination.to_string(), head.into_bytes())
}
