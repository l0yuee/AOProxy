//! 上游连接拨号。
//!
//! 将下游请求通过配置的上游代理转发到目标地址，支持四种上游类型：
//!
//! - `direct`：直接 TCP 连接目标。
//! - `http`：通过 HTTP CONNECT 隧道。
//! - `https`：通过 HTTPS CONNECT 隧道（TLS 连接到代理）。
//! - `socks5`：通过 SOCKS5 代理（支持用户名密码认证，远端 DNS 解析）。

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use crate::config::{join_host_port, Upstream, UpstreamKind};
use crate::error::{Error, Result};

/// 上游拨号结果：实现了 [`AsyncRead`] + [`AsyncWrite`] 的连接。
/// 用 enum 替代 Box<dyn…> 以避免堆分配（常见路径是 Direct 和 Socks5）。
pub enum UpstreamConn {
    Tcp(TcpStream),
    /// rustls 的会话状态有数 KB，直接内联会把整个 enum 撑到那个尺寸，
    /// 连 Direct 路径也要按最大变体搬运，故装箱。
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    /// 已建立的上游连接之上再套一层 TLS，用于 `https://` 目标。
    /// 内层可以是任意 UpstreamConn（直连、HTTP CONNECT 隧道、SOCKS5），故递归装箱。
    Nested(Box<tokio_rustls::client::TlsStream<UpstreamConn>>),
}

impl AsyncRead for UpstreamConn {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_read(cx, buf),
            Self::Nested(s) => std::pin::Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for UpstreamConn {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_write(cx, buf),
            Self::Nested(s) => std::pin::Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => std::pin::Pin::new(s).poll_flush(cx),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_flush(cx),
            Self::Nested(s) => std::pin::Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_shutdown(cx),
            Self::Nested(s) => std::pin::Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// 建立一条出站连接的总时限，含域名解析、TCP、上游代理的握手与 TLS。
///
/// 上游接了连接却一声不吭时（代理卡死、端口填错），没有它请求会永远挂着，客户端等不到
/// 任何错误。只限建立连接：发出请求之后等多久是目标的事，大模型想上几分钟很正常。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// 一个地址迟迟连不上时，隔多久并行试下一个（RFC 8305 的建议值）。
const NEXT_ADDRESS_DELAY: Duration = Duration::from_millis(250);

/// 建立到 `host:port` 的连接，路由由 `upstream` 配置决定；`use_tls` 为真时
/// 再与目标握一次 TLS，SNI 用 `host`。
///
/// 只负责建立连接，成败的日志由调用方记。
pub async fn connect(
    upstream: &Upstream,
    host: &str,
    port: u16,
    use_tls: bool,
) -> Result<UpstreamConn> {
    let establish = async {
        let conn = dial(upstream, host, port).await?;
        if use_tls {
            // 目标可能在 CONNECT 或 SOCKS5 隧道之后，所以套在任意内层之上。
            let tls = upgrade_tls(conn, host).await?;
            Ok(UpstreamConn::Nested(Box::new(tls)))
        } else {
            Ok(conn)
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, establish)
        .await
        .unwrap_or_else(|_| {
            Err(Error::UpstreamTimeout {
                // 走上游代理时卡住的多半是它，报它的地址才好排查。
                address: match (upstream.kind, &upstream.address) {
                    (UpstreamKind::Direct, _) | (_, None) => join_host_port(host, port),
                    (_, Some(proxy)) => proxy.clone(),
                },
                secs: CONNECT_TIMEOUT.as_secs(),
            })
        })
}

async fn dial(upstream: &Upstream, host: &str, port: u16) -> Result<UpstreamConn> {
    if upstream.kind == UpstreamKind::Direct {
        return Ok(UpstreamConn::Tcp(connect_tcp(host, port).await?));
    }
    let (proxy_host, proxy_port) = upstream.host_port()?;
    let tcp = connect_tcp(proxy_host, proxy_port).await?;
    let credentials = upstream.credentials();
    let result = match upstream.kind {
        UpstreamKind::Direct => unreachable!("handled above"),
        UpstreamKind::Http => {
            http_connect(UpstreamConn::Tcp(tcp), host, port, credentials).await
        }
        UpstreamKind::Https => {
            let tls = upgrade_tls(tcp, proxy_host).await?;
            http_connect(UpstreamConn::Tls(Box::new(tls)), host, port, credentials).await
        }
        UpstreamKind::Socks5 => socks5_connect(tcp, host, port, credentials).await,
    };
    // 连上之后又断开：补上是哪台代理，光一句「连接被重置」没法排查。
    result.map_err(|e| match e {
        Error::Io(source) => Error::UpstreamUnreachable {
            address: join_host_port(proxy_host, proxy_port),
            source,
        },
        other => other,
    })
}

// ─────────────── TCP ───────────────

async fn connect_tcp(host: &str, port: u16) -> Result<TcpStream> {
    let stream = race_addresses(host, port)
        .await
        .map_err(|source| Error::UpstreamUnreachable {
            address: join_host_port(host, port),
            source,
        })?;
    super::tune_socket(&stream);
    Ok(stream)
}

/// 解析域名并连上其中一个地址：前一个失败或 250ms 还没连上，就并行试下一个。
///
/// 逐个试的话，IPv6 不通的网络上每个请求都要先等满系统的连接超时（Linux 上约两分钟）
/// 才轮到能用的 IPv4 地址。
async fn race_addresses(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    let mut queue = interleave_families(resolved).into_iter();
    let mut attempts = tokio::task::JoinSet::new();
    let mut error: Option<std::io::Error> = None;
    loop {
        if let Some(addr) = queue.next() {
            attempts.spawn(TcpStream::connect(addr));
        } else if attempts.is_empty() {
            return Err(error.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "no address found for host")
            }));
        }
        tokio::select! {
            Some(done) = attempts.join_next() => match done {
                Ok(Ok(stream)) => return Ok(stream), // 其余尝试随 JoinSet 一起取消
                // 报第一个地址的错误。本机没有 IPv6 时那一族总是「网络不可达」，
                // 不能让它盖住真正的原因。
                Ok(Err(e)) => {
                    let keep = error
                        .as_ref()
                        .is_some_and(|first| first.kind() != std::io::ErrorKind::NetworkUnreachable);
                    if !keep {
                        error = Some(e);
                    }
                }
                Err(e) => error = Some(std::io::Error::other(e)),
            },
            _ = tokio::time::sleep(NEXT_ADDRESS_DELAY), if queue.len() > 0 => {}
        }
    }
}

/// 两种地址族交替排列，以系统排在最前的那一族开头。
fn interleave_families(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let first_is_v6 = addrs.first().is_some_and(SocketAddr::is_ipv6);
    let (preferred, other): (Vec<_>, Vec<_>) =
        addrs.into_iter().partition(|a| a.is_ipv6() == first_is_v6);
    let mut other = other.into_iter();
    let mut out = Vec::new();
    for addr in preferred {
        out.push(addr);
        out.extend(other.next());
    }
    out.extend(other);
    out
}

// ─────────────── HTTP CONNECT ───────────────

/// 在已连上代理的 `conn` 上请求一条到目标的隧道。
async fn http_connect(
    mut conn: UpstreamConn,
    target_host: &str,
    target_port: u16,
    credentials: Option<(&str, &str)>,
) -> Result<UpstreamConn> {
    // 主机名要拼进请求行，入口处都查过，这里再挡一道：混进换行就能伪造首部。
    if target_host.contains(|c: char| c.is_control() || c.is_whitespace()) {
        return Err(Error::InvalidAddress(target_host.escape_debug().to_string()));
    }
    // IPv6 字面量必须带方括号，否则 `::1:443` 分不出哪段是端口。
    let authority = join_host_port(target_host, target_port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((u, p)) = credentials {
        let cred = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
        req.push_str(&format!("Proxy-Authorization: Basic {cred}\r\n"));
    }
    req.push_str("\r\n");

    use tokio::io::AsyncWriteExt;
    conn.write_all(req.as_bytes()).await?;
    conn.flush().await?;
    read_connect_response(&mut conn, &authority).await?;
    Ok(conn)
}

/// CONNECT 应答头的长度上限。正常的应答只有几十个字节，这个值只用来挡住
/// 不停发数据却始终不给空行的上游，免得缓冲无限长大。
const MAX_CONNECT_RESPONSE: usize = 8 * 1024;

/// 读 CONNECT 应答头，读到空行为止，并确认状态码是 2xx（RFC 9110 §9.3.6）。
///
/// 逐字节读：应答头之后紧跟着的就是隧道数据——服务端先说话的协议（SSH、SMTP）
/// 会和应答挤在同一个包里到达，成块读会把它们一并吞进缓冲、随后丢掉。
/// 应答头只有几十个字节，逐字节读的代价可以忽略；TLS 上游读的是 rustls 已解密的
/// 缓冲，也不会每个字节都陷一次内核。
async fn read_connect_response<S>(stream: &mut S, target: &str) -> Result<()>
where
    S: AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut head = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && head.len() < MAX_CONNECT_RESPONSE {
        if stream.read(&mut byte).await.map_err(Error::Io)? == 0 {
            break;
        }
        head.push(byte[0]);
    }

    match parse_connect_status(&head) {
        200..=299 if head.ends_with(b"\r\n\r\n") => Ok(()),
        // 状态行说成功，应答头却没说完就断了或超长：隧道的起点无从确定。
        200..=299 => Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "incomplete CONNECT response from upstream proxy",
        ))),
        status => Err(Error::UpstreamConnectRejected {
            target: target.to_owned(),
            status,
        }),
    }
}

/// 取状态行里的状态码（`HTTP/1.1 200 Connection established` → 200），认不出来时为 0。
fn parse_connect_status(response: &[u8]) -> u16 {
    let text = String::from_utf8_lossy(response);
    text.lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

// ─────────────── SOCKS5 ───────────────

async fn socks5_connect(
    tcp: TcpStream,
    target_host: &str,
    target_port: u16,
    credentials: Option<(&str, &str)>,
) -> Result<UpstreamConn> {
    use tokio_socks::{tcp::Socks5Stream, TargetAddr};

    // 域名原样交给代理解析（远端 DNS），IP 则按地址发。
    let target = match target_host.parse::<IpAddr>() {
        Ok(ip) => TargetAddr::Ip(SocketAddr::new(ip, target_port)),
        Err(_) => TargetAddr::Domain(target_host.into(), target_port),
    };
    let stream = match credentials {
        Some((u, p)) => {
            Socks5Stream::connect_with_password_and_socket(tcp, target, u, p).await
        }
        None => Socks5Stream::connect_with_socket(tcp, target).await,
    }
    .map_err(Error::Socks)?;
    Ok(UpstreamConn::Tcp(stream.into_inner()))
}

// ─────────────── TLS 升级 ───────────────

/// 进程级共享的客户端 TLS 配置。
///
/// 根证书列表有几百条，每次建连都重新解析会明显拖慢握手，这里只构建一次。
/// ALPN 固定为 http/1.1：上游请求由 hyper 的 http1 客户端发出，不宣告 h2
/// 可以避免目标站点协商到我们不会说的协议。
fn client_config() -> Arc<rustls::ClientConfig> {
    use std::sync::OnceLock;
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    Arc::clone(CONFIG.get_or_init(|| {
        let root_store = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let mut cfg = rustls::ClientConfig::builder_with_provider(super::tls::crypto_provider())
            .with_safe_default_protocol_versions()
            .expect("ring 支持 rustls 默认的全部协议版本")
            .with_root_certificates(root_store)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    }))
}

/// 在任意已建立的流之上完成 TLS 握手，SNI 取 `server_name`。
async fn upgrade_tls<S>(stream: S, server_name: &str) -> Result<tokio_rustls::client::TlsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use rustls_pki_types::ServerName;
    use tokio_rustls::TlsConnector;

    let connector = TlsConnector::from(client_config());
    let name = ServerName::try_from(server_name.to_owned())
        .map_err(|_| Error::InvalidAddress(server_name.to_owned()))?;

    connector
        .connect(name, stream)
        .await
        .map_err(|source| Error::UpstreamTls {
            host: server_name.to_owned(),
            source,
        })
}

/// UpstreamConn 的内部类型都是 Unpin，显式声明以满足 copy_bidirectional 的约束。
impl Unpin for UpstreamConn {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_families_alternate() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let (v6a, v6b, v4a, v4b) =
            (a("[::1]:1"), a("[::2]:1"), a("1.1.1.1:1"), a("2.2.2.2:1"));
        assert_eq!(
            interleave_families(vec![v6a, v6b, v4a, v4b]),
            [v6a, v4a, v6b, v4b]
        );
        assert_eq!(interleave_families(vec![v4a, v6a, v6b]), [v4a, v6a, v6b]);
        assert!(interleave_families(vec![]).is_empty());
    }
}
