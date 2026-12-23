//! 正向代理处理器。
//!
//! 支持三种协议，由第一个字节决定：
//!
//! - `0x05` → SOCKS5 服务端
//! - `CONNECT ` → HTTP CONNECT 隧道
//! - 其他 HTTP 方法 → 绝对形式 HTTP 代理
//!
//! 第一个字节由 [`listener`] 读出（它顺带负责「迟迟不发数据」的超时），装在
//! [`PeekStream`] 里交过来，后续解析看到的仍是完整的流。处理器对入站流类型泛型，
//! 因此明文入站和 TLS 入站（握手也在 [`listener`] 层完成）走的是同一套代码。
//!
//! [`listener`]: crate::engine::listener

use std::net::SocketAddr;
use std::sync::Arc;

use http::{Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::config::Rule;
use crate::engine::auth;
use crate::engine::http_relay::{
    self, copy_tunnel, drain_body, empty_body, gateway_error, log_upstream_failure, text_response,
    BoxError, Destination, ProxyBody, Tunnel, TunnelPeer, TunnelSlot, DRAIN_LIMIT_UNAUTHENTICATED,
};
use crate::engine::listener::HANDSHAKE_TIMEOUT;
use crate::engine::upstream;
use crate::error::Error;
use crate::status::Stats;

// ─────────────── 公开入口 ───────────────

/// 处理一条正向代理连接。`stream` 已是明文（TLS 入站在上层解密），首字节已读出待还。
pub async fn handle_forward<S>(
    stream: PeekStream<S>,
    peer_addr: SocketAddr,
    rule: &Arc<Rule>,
    stats: &Arc<Stats>,
    cancel: &CancellationToken,
) -> Result<(), BoxError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if stream.peeked() == Some(0x05) {
        handle_socks5(stream, peer_addr, rule, stats).await
    } else {
        http_relay::serve_connection(stream, rule, stats, cancel, |req, slot| {
            serve_http_proxy(req, peer_addr, Arc::clone(rule), Arc::clone(stats), slot)
        })
        .await
    }
}

// ─────────────── PeekStream ───────────────

/// 把嗅探时读走的首字节补回流首。
pub struct PeekStream<S> {
    inner: S,
    peeked: Option<u8>,
}

impl<S> PeekStream<S> {
    /// 用已读出的首字节构造：下一次读会先拿到这个字节。
    pub fn with_byte(inner: S, byte: u8) -> Self {
        Self {
            inner,
            peeked: Some(byte),
        }
    }

    /// 还没被读走的那个首字节。
    pub fn peeked(&self) -> Option<u8> {
        self.peeked
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PeekStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.peeked.is_some() {
            // 容量为 0 时不能取出，否则字节会丢；直接返回等调用方给缓冲。
            if buf.remaining() == 0 {
                return std::task::Poll::Ready(Ok(()));
            }
            let byte = self.peeked.take().unwrap_or_default();
            buf.put_slice(&[byte]);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PeekStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

// ─────────────── HTTP 代理 ───────────────

async fn serve_http_proxy(
    req: Request<Incoming>,
    peer_addr: SocketAddr,
    rule: Arc<Rule>,
    stats: Arc<Stats>,
    slot: TunnelSlot,
) -> Response<ProxyBody> {
    // ── 代理认证 ──
    let credential = req
        .headers()
        .get(http::header::PROXY_AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if !auth::check_basic(&rule.auth, credential).is_ok() {
        auth::record_failure(&rule, &stats, peer_addr);
        // CONNECT 没有请求体，后面跟着的都是隧道数据，不能去读。
        if req.method() != Method::CONNECT {
            drain_body(req.into_body(), DRAIN_LIMIT_UNAUTHENTICATED).await;
        }
        return http_relay::proxy_auth_required();
    }

    if req.method() == Method::CONNECT {
        handle_connect(req, peer_addr, &rule, &stats, &slot).await
    } else {
        handle_absolute_form(req, &rule, &stats, &slot).await
    }
}

/// CONNECT 隧道。先拨通上游再回 200，避免客户端在一个注定失败的隧道里发数据。
///
/// 隧道本身不在这里跑：200 发出去之前 hyper 不会交出连接，所以把拨通的上游
/// 留在 `slot` 里，由连接任务在 hyper 收尾后接手（见 [`http_relay::serve_connection`]）。
async fn handle_connect(
    mut req: Request<Incoming>,
    peer_addr: SocketAddr,
    rule: &Rule,
    stats: &Stats,
    slot: &TunnelSlot,
) -> Response<ProxyBody> {
    let Some((host, port)) = req
        .uri()
        .authority()
        .and_then(|a| crate::config::parse_host_port(a.as_str()).ok())
    else {
        return text_response(StatusCode::BAD_REQUEST, "Bad CONNECT target");
    };

    let target = crate::config::join_host_port(host, port);
    let conn = match upstream::connect(&rule.upstream, host, port, false).await {
        Ok(c) => c,
        Err(e) => {
            stats.error();
            log_upstream_failure(&rule.id, &target, &e.localized());
            return gateway_error(&e);
        }
    };
    log_tunnel_open(rule, peer_addr, &target);

    *slot.lock() = Some(Tunnel {
        client: hyper::upgrade::on(&mut req),
        upstream: TunnelPeer::Conn(conn),
    });

    // 200 的响应体必须为空，其后的字节属于隧道。
    Response::new(empty_body())
}

fn log_tunnel_open(rule: &Rule, peer_addr: SocketAddr, target: &str) {
    tracing::info!(
        rule_id = %rule.id,
        "{}",
        crate::i18n::tr_args(
            "log.conn_open",
            &[("peer", &peer_addr.to_string()), ("target", target)]
        )
    );
}

/// 绝对形式请求（`GET http://host/path HTTP/1.1`）：改写成 origin-form 转给上游。
async fn handle_absolute_form(
    req: Request<Incoming>,
    rule: &Rule,
    stats: &Stats,
    slot: &TunnelSlot,
) -> Response<ProxyBody> {
    let uri = req.uri().clone();
    let Some(authority) = uri.authority() else {
        // 没有 authority 说明这不是代理请求，而是把代理端口当普通服务器用了。
        return text_response(
            StatusCode::BAD_REQUEST,
            "AOProxy: absolute-form URI required. This port is a forward proxy, not an API base URL\n",
        );
    };
    // 别的 scheme（`wss://`、`ftp://`）不能当成明文 HTTP 发出去。
    let use_tls = match uri.scheme_str() {
        Some("http") => false,
        Some("https") => true,
        _ => return text_response(StatusCode::BAD_REQUEST, "Unsupported URI scheme"),
    };
    // `Authority::host()` 给 IPv6 字面量留着方括号（`[::1]`），那是 URL 的语法；
    // 拨号、SNI 与 `Host` 头要的都是裸地址。
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let dest = Destination {
        use_tls,
        host,
        port: authority.port_u16().unwrap_or(if use_tls { 443 } else { 80 }),
        path: uri.path_and_query().map_or("/", |p| p.as_str()),
    };
    http_relay::forward(req, dest, rule, stats, slot).await
}

// ─────────────── SOCKS5 ───────────────

/// RFC 1928 服务端，只支持 CONNECT；认证走 RFC 1929 用户名密码。
async fn handle_socks5<S>(
    mut stream: S,
    peer_addr: SocketAddr,
    rule: &Arc<Rule>,
    stats: &Arc<Stats>,
) -> Result<(), BoxError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    // 协商由客户端掌控节奏，拖着不说完就一直占着连接，所以限时；拨号另有自己的时限。
    let Some((host, port)) = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        socks5_negotiate(&mut stream, peer_addr, rule, stats),
    )
    .await
    .map_err(|_| BoxError::from(format!("SOCKS5 negotiation with {peer_addr} timed out")))??
    else {
        return Ok(());
    };

    // ── 阶段 4：拨号后再回应答 ──
    let target = crate::config::join_host_port(&host, port);
    let conn = match upstream::connect(&rule.upstream, &host, port, false).await {
        Ok(c) => c,
        Err(e) => {
            // 已经记过账、写过日志，不再作为连接错误往上报，免得同一次失败算两遍。
            stats.error();
            log_upstream_failure(&rule.id, &target, &e.localized());
            socks5_reply(&mut stream, socks5_error_code(&e)).await?;
            shutdown_after_reply(&mut stream).await;
            return Ok(());
        }
    };
    socks5_reply(&mut stream, 0x00).await?;
    log_tunnel_open(rule, peer_addr, &target);
    copy_tunnel(&mut stream, conn, &rule.id).await;
    Ok(())
}

/// 拨号失败对应的 SOCKS5 应答码（RFC 1928 §6）。
fn socks5_error_code(e: &Error) -> u8 {
    use std::io::ErrorKind;
    match e {
        Error::UpstreamUnreachable { source, .. } => match source.kind() {
            ErrorKind::ConnectionRefused => 0x05,
            ErrorKind::NetworkUnreachable => 0x03,
            _ => 0x04, // host unreachable，含域名解析失败
        },
        Error::UpstreamTimeout { .. } => 0x04,
        _ => 0x01, // general failure
    }
}

/// SOCKS5 客户端送来的域名能不能用。
///
/// 这段字节会原样写进发给 HTTP 上游的 CONNECT 请求行：放过换行符，客户端就能往里
/// 塞自己的首部，而那条连接上带着用户的上游凭据。
fn valid_domain(name: &str) -> bool {
    if name.contains(':') {
        return name.parse::<std::net::Ipv6Addr>().is_ok();
    }
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "/\\@[]?#".contains(c))
}

/// SOCKS5 协商：方法选择、用户名密码子协商、CONNECT 请求，返回客户端要连的目标。
///
/// 协商失败时已经回过拒绝应答并关闭了写方向，调用方只需收尾。认证没通过返回
/// `Ok(None)`：它另有计数，不算连接错误。
async fn socks5_negotiate<S>(
    stream: &mut S,
    peer_addr: SocketAddr,
    rule: &Rule,
    stats: &Stats,
) -> Result<Option<(String, u16)>, BoxError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    // ── 阶段 1：方法协商 ──
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err("invalid SOCKS5 version".into());
    }
    let mut methods = vec![0u8; head[1] as usize];
    stream.read_exact(&mut methods).await?;

    let credentials = auth::socks5_credentials(&rule.auth);
    let wanted = if credentials.is_some() { 0x02 } else { 0x00 };
    if !methods.contains(&wanted) {
        stream.write_all(&[0x05, 0xFF]).await?;
        shutdown_after_reply(stream).await;
        if credentials.is_some() {
            // 规则要认证而客户端没带凭据，与 HTTP 那边的 407 是同一回事。
            auth::record_failure(rule, stats, peer_addr);
            return Ok(None);
        }
        return Err(format!("no acceptable SOCKS5 auth method from {peer_addr}").into());
    }
    stream.write_all(&[0x05, wanted]).await?;

    // ── 阶段 2：用户名密码子协商（RFC 1929）──
    if wanted == 0x02 {
        let mut ver = [0u8; 1];
        stream.read_exact(&mut ver).await?;
        if ver[0] != 0x01 {
            return Err("invalid SOCKS5 auth sub-negotiation version".into());
        }

        let mut len = [0u8; 1];
        stream.read_exact(&mut len).await?;
        let mut user = vec![0u8; len[0] as usize];
        stream.read_exact(&mut user).await?;

        stream.read_exact(&mut len).await?;
        let mut pass = vec![0u8; len[0] as usize];
        stream.read_exact(&mut pass).await?;

        if !auth::check_socks5(&rule.auth, &user, &pass).is_ok() {
            auth::record_failure(rule, stats, peer_addr);
            stream.write_all(&[0x01, 0x01]).await?;
            shutdown_after_reply(stream).await;
            return Ok(None);
        }
        stream.write_all(&[0x01, 0x00]).await?;
    }

    // ── 阶段 3：请求 ──
    let mut req = [0u8; 4];
    stream.read_exact(&mut req).await?;
    if req[0] != 0x05 {
        return Err("invalid SOCKS5 request version".into());
    }

    let (host, port) = match req[3] {
        0x01 => {
            let mut octets = [0u8; 4];
            stream.read_exact(&mut octets).await?;
            (std::net::Ipv4Addr::from(octets).to_string(), read_port(stream).await?)
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            stream.read_exact(&mut name).await?;
            let port = read_port(stream).await?;
            match String::from_utf8(name) {
                Ok(name) if valid_domain(&name) => (name, port),
                _ => {
                    socks5_reply(stream, 0x01).await?;
                    shutdown_after_reply(stream).await;
                    return Err(format!("invalid SOCKS5 domain name from {peer_addr}").into());
                }
            }
        }
        0x04 => {
            let mut octets = [0u8; 16];
            stream.read_exact(&mut octets).await?;
            (std::net::Ipv6Addr::from(octets).to_string(), read_port(stream).await?)
        }
        atyp => {
            // 地址长度取决于 atyp，认不出来就无从跳过后续字节，只能连同应答一起收摊。
            socks5_reply(stream, 0x08).await?; // address type not supported
            shutdown_after_reply(stream).await;
            return Err(format!("unsupported SOCKS5 atyp 0x{atyp:02x}").into());
        }
    };

    // ── 阶段 3.5：拒绝非 CONNECT 命令 ──
    //
    // 这一步必须排在地址读完之后：应答写进内核发送缓冲后若立刻关闭套接字，而接收
    // 缓冲里还压着没读走的地址字节，Windows 会以 RST 收尾（Linux 同样如此），
    // 客户端连同应答一起丢掉，只看到"连接被重置"。读完整条请求再答，才能正常 FIN。
    if req[1] != 0x01 {
        socks5_reply(stream, 0x07).await?; // command not supported
        shutdown_after_reply(stream).await;
        return Err(format!("unsupported SOCKS5 cmd 0x{:02x} from {peer_addr}", req[1]).into());
    }

    Ok(Some((host, port)))
}

/// 写完拒绝应答后优雅收尾：先刷缓冲，再关闭写方向发出 FIN。
///
/// 少了这一步就直接 drop 套接字，应答虽已写进发送缓冲，却可能被随后的 RST 一起
/// 作废——客户端看到的是"连接被重置"，而不是我们想告诉它的那个错误码。
async fn shutdown_after_reply<S>(stream: &mut S)
where
    S: AsyncWrite + Unpin,
{
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// SOCKS5 应答。绑定地址填 `0.0.0.0:0`——客户端只看状态码，不用这个地址。
async fn socks5_reply<S>(stream: &mut S, code: u8) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    stream
        .write_all(&[0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
}

async fn read_port<S>(stream: &mut S) -> std::io::Result<u16>
where
    S: AsyncRead + Unpin,
{
    let mut port = [0u8; 2];
    stream.read_exact(&mut port).await?;
    Ok(u16::from_be_bytes(port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn peek_stream_replays_first_byte() {
        let (mut client, server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            client.write_all(b"\x05\x01\x00").await.unwrap();
        });

        let mut server = server;
        let mut first = [0u8; 1];
        server.read_exact(&mut first).await.unwrap();
        assert_eq!(first[0], 0x05);

        // 嗅探读走的字节必须还回来，否则 SOCKS5 会丢掉版本号
        let mut peeked = PeekStream::with_byte(server, first[0]);
        let mut all = [0u8; 3];
        peeked.read_exact(&mut all).await.unwrap();
        assert_eq!(&all, b"\x05\x01\x00");
    }

    #[test]
    fn socks5_domain_must_be_a_plain_host() {
        for good in ["example.com", "127.0.0.1", "::1", "例子.com", "a_b.internal"] {
            assert!(valid_domain(good), "{good}");
        }
        for bad in ["", "a.com:443", "a b", "a\r\nX-Injected: 1", "a/b", "u@h", "[::1]", "a\0"] {
            assert!(!valid_domain(bad), "{bad:?}");
        }
    }

    // ── counter 补充：初始值为零 ─────────────────────────────

    #[test]
    fn byte_counters_initial_zero() {
        use crate::engine::counter::ByteCounters;
        let c = ByteCounters::new();
        assert_eq!(c.get(), (0, 0));
    }

    #[tokio::test]
    async fn counting_stream_accumulates_across_calls() {
        use crate::engine::counter::{ByteCounters, CountingStream};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut client, server) = tokio::io::duplex(256);
        let counters = ByteCounters::new();
        let mut counted = CountingStream::new(server, counters.clone());

        // 两次写入
        client.write_all(b"aaa").await.unwrap();
        client.write_all(b"bb").await.unwrap();

        let mut buf = [0u8; 5];
        counted.read_exact(&mut buf).await.unwrap();

        // 两次写回
        counted.write_all(b"x").await.unwrap();
        counted.write_all(b"yz").await.unwrap();

        // up = 5（读了 5 字节），down = 3（写了 3 字节）
        assert_eq!(counters.get(), (5, 3));
    }
}
