//! HTTP 转发公共层：正向代理（绝对形式请求）与反向代理共用。
//!
//! 1. [`serve_connection`]：在一条入站连接上跑 HTTP/1.1，规则停止时让它收尾，
//!    连接升级（CONNECT、WebSocket）后接着跑隧道。
//! 2. [`forward`]：把一条请求转给目标——拨号、清洗首部、流式中继响应。
//! 3. 首部工具：剥 hop-by-hop 头（RFC 9110 §7.6.1），重写 `Host`。
//!
//! 请求体与响应体全程流式，不落地缓冲，因此 SSE 能逐块送达。
//!
//! 这里不碰 `Authorization`、`x-api-key`、`anthropic-*`、`openai-*` 等头，
//! 它们原样透传，也从不写进日志。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_LENGTH, EXPECT, TRANSFER_ENCODING, UPGRADE};
use http::uri::PathAndQuery;
use http::{HeaderMap, HeaderValue, Response, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Incoming};
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper::Request;
use hyper_util::rt::{TokioIo, TokioTimer};
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::config::{join_host_port, Rule};
use crate::engine::counter::{ByteCounters, CountingStream};
use crate::engine::listener::HANDSHAKE_TIMEOUT;
use crate::engine::upstream::{self, UpstreamConn};
use crate::error::Error;
use crate::format::{format_bytes, format_duration};
use crate::i18n::tr_args;
use crate::status::Stats;

/// 处理器统一的错误类型。连接级错误都被包成它，由调用方决定怎么记日志。
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// 响应体：上游响应直接装箱透传，自造的错误页用 [`text_response`] 生成。
pub type ProxyBody = BoxBody<Bytes, hyper::Error>;

// ─────────────── 入站连接 ───────────────

/// 一条等着接手的隧道：客户端那头由 hyper 升级后交出，上游那头已经就绪或同样待升级。
pub struct Tunnel {
    pub client: OnUpgrade,
    pub upstream: TunnelPeer,
}

pub enum TunnelPeer {
    /// CONNECT：拨通的连接直接就是隧道。
    Conn(UpstreamConn),
    /// WebSocket：上游也走了一次 HTTP 升级。
    Upgrade(OnUpgrade),
}

/// 一条入站连接的处理上下文，这条连接上的各个请求共用。
#[derive(Clone)]
pub struct Session {
    pub rule: Arc<Rule>,
    pub stats: Arc<Stats>,
    pub peer_addr: SocketAddr,
    /// 触发即表示规则已停止、改动或删除：不再接新活，正在传的响应传完。
    pub cancel: CancellationToken,
    /// 触发即切断隧道。只在规则被关掉或删除时触发，改动规则不会。
    pub cut: CancellationToken,
    /// 请求处理函数留给连接任务接手的隧道。一条连接升级之后就不再有下一个请求，
    /// 所以至多装一条。
    tunnel: Arc<Mutex<Option<Tunnel>>>,
}

impl Session {
    pub fn new(
        rule: Arc<Rule>,
        stats: Arc<Stats>,
        peer_addr: SocketAddr,
        cancel: CancellationToken,
        cut: CancellationToken,
    ) -> Self {
        Self {
            rule,
            stats,
            peer_addr,
            cancel,
            cut,
            tunnel: Arc::default(),
        }
    }

    /// 200 / 101 发出去之前 hyper 不会交出连接，隧道先存着，由 [`serve_connection`] 接手。
    pub fn set_tunnel(&self, tunnel: Tunnel) {
        *self.tunnel.lock() = Some(tunnel);
    }

    /// 记一次转发失败：计数、留给界面显示、写日志。
    pub fn fail(&self, reason: String) {
        tracing::warn!(rule_id = %self.rule.id, "{reason}");
        self.stats.record_failure(reason);
    }

    /// 拨通目标，失败已经记过。规则在此期间停止则返回 `Err(None)`：请求还没送出去，
    /// 不必为它拖着不退出，目标或上游连不上时那一拖就是半分钟。
    pub async fn dial(
        &self,
        host: &str,
        port: u16,
        use_tls: bool,
    ) -> Result<UpstreamConn, Option<Error>> {
        let dialing = upstream::connect(&self.rule.upstream, host, port, use_tls);
        match self.cancel.run_until_cancelled(dialing).await {
            Some(Ok(conn)) => Ok(conn),
            Some(Err(e)) => {
                self.forward_failed(&join_host_port(host, port), &e.localized());
                Err(Some(e))
            }
            None => Err(None),
        }
    }

    fn forward_failed(&self, target: &str, reason: &str) {
        self.fail(tr_args("log.upstream_failed", &[("target", target), ("reason", reason)]));
    }
}

/// 在一条入站连接上跑 HTTP/1.1，直到连接关闭；升级成隧道的，跑到隧道关闭。
///
/// `cancel` 触发（规则停止、改动、删除）后不再接受这条连接上的新请求：正在传的响应
/// 传完就关。只停监听是不够的——客户端的长连接会一直用着旧的目标、上游与凭据。
pub async fn serve_connection<S, H, F>(
    stream: S,
    session: &Session,
    handler: H,
) -> Result<(), BoxError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: Fn(Request<RequestBody>, Session) -> F,
    F: std::future::Future<Output = Response<ProxyBody>>,
{
    let served = AtomicBool::new(false);
    let service = service_fn(|req: Request<Incoming>| {
        served.store(true, Ordering::Relaxed);
        let response = handler(RequestBody::wrap(req), session.clone());
        async move { Ok::<_, std::convert::Infallible>(response.await) }
    });

    // 不设 timer 的话 hyper 默认的请求头超时不生效，慢吞吞发头的连接会一直挂着。
    let conn = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HANDSHAKE_TIMEOUT)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::pin!(conn);

    let result = tokio::select! {
        result = conn.as_mut() => result,
        _ = session.cancel.cancelled() => {
            // 一个完整的请求都还没来过，没有要传完的东西。等下去的话，请求头只发了一半的
            // 连接会把退出拖到请求头超时。
            if !served.load(Ordering::Relaxed) {
                return Ok(());
            }
            conn.as_mut().graceful_shutdown();
            conn.await
        }
    };
    let served = served.load(Ordering::Relaxed);
    match result {
        Ok(()) => {}
        // 服务过请求之后空闲到时限：正常的长连接收尾，不是错误。
        Err(e) if e.is_timeout() && served => return Ok(()),
        // 响应体断在半路。客户端看到的只是回答戛然而止，得说清断在哪一头。
        Err(e) if e.is_user() => {
            let cause = std::error::Error::source(&e).map_or_else(|| e.to_string(), ToString::to_string);
            session.fail(tr_args("log.response_cut", &[("reason", &cause)]));
            return Ok(());
        }
        // 响应还没传完客户端就走了：取消生成、关掉终端都会这样，不算错误。
        Err(e) if served && !e.is_parse() => {
            tracing::debug!(rule_id = %session.rule.id, "{} left early: {e}", session.peer_addr);
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    }

    // 升级后的隧道就在这条连接自己的任务里接着跑，而不是另起任务：连接的结算在本函数
    // 返回之后才做，隧道若跑在别处，活跃数会在隧道还开着的时候就归零。
    let tunnel = session.tunnel.lock().take();
    if let Some(tunnel) = tunnel {
        run_tunnel(tunnel, session).await;
    }
    Ok(())
}

/// 等两头都交出连接，然后双向转发到隧道关闭。
async fn run_tunnel(tunnel: Tunnel, session: &Session) {
    let failed = |e: hyper::Error| {
        session.stats.error();
        tracing::debug!(rule_id = %session.rule.id, "connection upgrade failed: {e}");
    };
    let mut client = match tunnel.client.await {
        Ok(upgraded) => TokioIo::new(upgraded),
        Err(e) => return failed(e),
    };
    match tunnel.upstream {
        TunnelPeer::Conn(conn) => copy_tunnel(&mut client, conn, session).await,
        TunnelPeer::Upgrade(upgrade) => match upgrade.await {
            Ok(upgraded) => copy_tunnel(&mut client, TokioIo::new(upgraded), session).await,
            Err(e) => failed(e),
        },
    }
}

/// 双向复制到任一端关闭，或规则被关掉、删除，记一行日志。
///
/// 隧道里跑着什么从外面看不出来，也就等不到「这一个响应传完」：客户端的长连接能开上几个
/// 小时，不切断的话，规则停了流量却还在走。
///
/// 隧道里的字节不在这里入账：客户端连接底下就是监听器包的那层计数流，再记就重复了。
/// `copy_bidirectional` 出错时（多半是某一端被重置）不给计数，所以在上游那一侧
/// 套一层计数流，供日志使用。
pub async fn copy_tunnel<A, B>(client: &mut A, upstream: B, session: &Session)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let start = Instant::now();
    let counters = ByteCounters::new();
    let mut upstream = CountingStream::new(upstream, counters.clone());
    let copying = tokio::io::copy_bidirectional(client, &mut upstream);
    let _ = session.cut.run_until_cancelled(copying).await;
    // 计数流的「上/下」是站在被包的那一端说的：从上游读出的是隧道的下行，
    // 写进上游的才是上行，这里要对调。
    let (down, up) = counters.get();
    tracing::info!(
        rule_id = %session.rule.id,
        "{}",
        tr_args(
            "log.tunnel_close",
            &[
                ("up", &format_bytes(up)),
                ("down", &format_bytes(down)),
                ("dur", &format_duration(start.elapsed())),
            ],
        )
    );
}

// ─────────────── 转发一条请求 ───────────────

/// 请求要送去哪里。
pub struct Destination<'a> {
    pub use_tls: bool,
    pub host: &'a str,
    pub port: u16,
    /// 路径与查询串。
    pub path: &'a str,
}

/// 把请求转给目标，返回要回给客户端的响应。失败时回 502 / 504，不会报错。
pub async fn forward(
    mut req: Request<RequestBody>,
    dest: Destination<'_>,
    session: &Session,
) -> Response<ProxyBody> {
    let Destination { use_tls, host, port, path } = dest;
    let rule_id = &session.rule.id;
    let method = req.method().clone();
    tracing::debug!(
        rule_id = %rule_id,
        "{}",
        tr_args(
            "log.request",
            &[("method", method.as_str()), ("path", path_only(path))]
        )
    );
    let Ok(uri) = path.parse::<PathAndQuery>().map(Uri::from) else {
        return text_response(StatusCode::BAD_REQUEST, "Bad request URI");
    };

    let start = Instant::now();
    let conn = match session.dial(host, port, use_tls).await {
        Ok(conn) => conn,
        Err(e) => return gateway_error(e.as_ref()),
    };

    // WebSocket：升级首部是逐跳的，照常剥掉就成了普通 GET。客户端确实要升级时，
    // 两头各自升级，再把两条连接接起来。
    let websocket = wants_websocket(req.headers());
    let client_upgrade = websocket.then(|| hyper::upgrade::on(&mut req));

    let (mut parts, body) = req.into_parts();
    parts.headers = strip_hop_by_hop(&parts.headers);
    if websocket {
        set_websocket_upgrade(&mut parts.headers);
    }
    set_host(
        &mut parts.headers,
        &host_header(host, port, if use_tls { 443 } else { 80 }),
    );
    parts.version = http::Version::HTTP_11;
    parts.uri = uri;
    // GET 一类的请求带着分块的请求体时，不写明的话 hyper 当它没有请求体，内容就丢了。
    if body.size_hint().exact().is_none() {
        parts.headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    }

    let mut resp = match exchange(conn, Request::from_parts(parts, body)).await {
        Ok(resp) => resp,
        Err(e) => {
            session.forward_failed(&join_host_port(host, port), &e.to_string());
            return text_response(
                StatusCode::BAD_GATEWAY,
                "AOProxy: the target closed the connection without a valid response\n",
            );
        }
    };

    let is_sse = is_event_stream(resp.headers());
    tracing::info!(
        rule_id = %rule_id,
        "{}",
        tr_args(
            "log.response",
            &[
                ("method", method.as_str()),
                ("path", path_only(path)),
                ("status", resp.status().as_str()),
                ("dur", &format_duration(start.elapsed())),
                ("extra", if is_sse { " · SSE" } else { "" }),
            ],
        )
    );

    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(client) = client_upgrade else {
            // 没要求升级却回 101：照抄给客户端只会让它卡住。
            session.stats.error();
            return text_response(
                StatusCode::BAD_GATEWAY,
                "AOProxy: the target sent an unexpected protocol upgrade\n",
            );
        };
        // 规则在握手途中停了：连接正在收尾，hyper 不会再升级它。
        if session.cancel.is_cancelled() {
            return gateway_error(None);
        }
        session.set_tunnel(Tunnel {
            client,
            upstream: TunnelPeer::Upgrade(hyper::upgrade::on(&mut resp)),
        });
        let mut out = relay_response(resp);
        set_websocket_upgrade(out.headers_mut());
        return out;
    }
    relay_response(resp)
}

/// 在拨通的连接上发出请求，等到响应头为止。
///
/// 这一步不限时：大模型可能要想很久才开始回话。
/// 连接驱动任务随响应体存活；响应体被读完或丢弃后它自然结束。
async fn exchange(
    conn: UpstreamConn,
    req: Request<RequestBody>,
) -> Result<Response<Incoming>, hyper::Error> {
    let conn = ReadsAfterFailedWrite { inner: conn, broken: false };
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(conn)).await?;
    tokio::spawn(async move {
        // 上游主动断开是常态（`Connection: close`、SSE 结束），故只记 debug。
        if let Err(e) = connection.with_upgrades().await {
            tracing::debug!("upstream connection ended: {e}");
        }
    });
    sender.send_request(req).await
}

/// 发给目标的一侧写不进去之后，照样把对方已经送来的应答读完。
///
/// 目标没收完请求体就回了 413 并断开时，应答和「连接被重置」几乎同时到。hyper 一遇到写错误
/// 就收摊，那份应答读都不读就丢了，客户端只得到一个 502。所以写失败之后假装都写进去了，
/// 成败改由读的一侧判断：连接既已断开，它马上就会读到应答、EOF 或错误。
struct ReadsAfterFailedWrite<S> {
    inner: S,
    broken: bool,
}

impl<S: Unpin> ReadsAfterFailedWrite<S> {
    /// 跑一次写操作；写坏了就记下来，此后一律当成写成了，返回 `assumed`。
    fn attempt<T>(
        &mut self,
        assumed: T,
        op: impl FnOnce(std::pin::Pin<&mut S>) -> std::task::Poll<std::io::Result<T>>,
    ) -> std::task::Poll<std::io::Result<T>> {
        if self.broken {
            return std::task::Poll::Ready(Ok(assumed));
        }
        match op(std::pin::Pin::new(&mut self.inner)) {
            std::task::Poll::Ready(Err(e)) => {
                tracing::debug!("the target stopped reading the request: {e}");
                self.broken = true;
                std::task::Poll::Ready(Ok(assumed))
            }
            other => other,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ReadsAfterFailedWrite<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ReadsAfterFailedWrite<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.attempt(buf.len(), |inner| inner.poll_write(cx, buf))
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.attempt((), |inner| inner.poll_flush(cx))
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.attempt((), |inner| inner.poll_shutdown(cx))
    }
}

/// 拨号失败对应的应答，`None` 表示规则已停。正文只说是哪一类问题，不带地址：
/// 上游代理是谁不该告诉客户端。
pub fn gateway_error(e: Option<&Error>) -> Response<ProxyBody> {
    let Some(e) = e else {
        return text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "AOProxy: this rule was stopped or changed, please try again\n",
        );
    };
    let (status, body) = match e {
        Error::UpstreamTimeout { .. } => (
            StatusCode::GATEWAY_TIMEOUT,
            "AOProxy: timed out connecting to the target or the upstream proxy\n",
        ),
        Error::UpstreamConnectRejected { status: 407, .. } => (
            StatusCode::BAD_GATEWAY,
            "AOProxy: the upstream proxy rejected the configured credentials\n",
        ),
        Error::UpstreamConnectRejected { .. } => (
            StatusCode::BAD_GATEWAY,
            "AOProxy: the upstream proxy refused to connect to the target\n",
        ),
        Error::Socks(_) => (
            StatusCode::BAD_GATEWAY,
            "AOProxy: the SOCKS5 upstream proxy failed\n",
        ),
        _ => (
            StatusCode::BAD_GATEWAY,
            "AOProxy: cannot connect to the target or the upstream proxy\n",
        ),
    };
    text_response(status, body)
}

/// 出错时最多替客户端读掉多少请求体：带图片、长上下文的请求有几十 MB。
const DRAIN_LIMIT: usize = 32 * 1024 * 1024;
/// 没通过认证的客户端只给这么多，不值得为它搬运太多数据。
const DRAIN_LIMIT_UNAUTHENTICATED: usize = 1024 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// 客户端的请求体。没读完就被丢弃时，剩下的在后台读掉。
///
/// 应答先于请求体结束的情形很多：拨不通、认证没过、目标没收完就回了 413。此时若不再读，
/// 连接会在客户端还在写的时候关闭，它看到的是「连接被重置」，而不是我们想告诉它的
/// 那个状态码。放在 `Drop` 里是因为丢弃它的不只是这里的代码：目标中途断开时，
/// 丢掉它的是 hyper。限量限时，读不完就算了。
pub struct RequestBody {
    inner: Option<Incoming>,
    drain_limit: usize,
    /// 客户端声明了 `Expect: 100-continue`，而请求体还没有被读过。此时它一个字节都不会
    /// 发；去读等于叫它发，反倒让它白传一遍。
    awaiting_continue: bool,
}

impl RequestBody {
    fn wrap(req: Request<Incoming>) -> Request<Self> {
        let awaiting_continue = header_lists(req.headers(), EXPECT, "100-continue");
        req.map(|body| Self {
            inner: Some(body),
            drain_limit: DRAIN_LIMIT,
            awaiting_continue,
        })
    }

    /// 请求没通过认证：少读一些。
    pub fn reject(&mut self) {
        self.drain_limit = DRAIN_LIMIT_UNAUTHENTICATED;
    }
}

impl Body for RequestBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, hyper::Error>>> {
        self.awaiting_continue = false;
        match self.inner.as_mut() {
            Some(body) => std::pin::Pin::new(body).poll_frame(cx),
            None => std::task::Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.as_ref().is_none_or(Body::is_end_stream)
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.as_ref().map_or_else(Default::default, Body::size_hint)
    }
}

impl Drop for RequestBody {
    fn drop(&mut self) {
        if self.awaiting_continue || self.is_end_stream() {
            return;
        }
        // 进程退出、运行时正在拆除时没有地方可以 spawn，那时也不必读了。
        let (Some(body), Ok(runtime)) =
            (self.inner.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        runtime.spawn(tokio::time::timeout(DRAIN_TIMEOUT, drain(body, self.drain_limit)));
    }
}

async fn drain(mut body: Incoming, limit: usize) {
    let mut seen = 0;
    while let Some(Ok(frame)) = body.frame().await {
        seen += frame.data_ref().map_or(0, Bytes::len);
        if seen > limit {
            break;
        }
    }
}

// ─────────────── 响应构造 ───────────────

/// 构造纯文本响应（错误页 / 认证质询）。
pub fn text_response(status: StatusCode, body: &'static str) -> Response<ProxyBody> {
    let mut resp = Response::new(
        Full::new(Bytes::from_static(body.as_bytes()))
            .map_err(|never| match never {})
            .boxed(),
    );
    *resp.status_mut() = status;
    resp
}

/// 407 质询，要求客户端补上 `Proxy-Authorization`。
pub fn proxy_auth_required() -> Response<ProxyBody> {
    let mut resp = text_response(
        StatusCode::PROXY_AUTHENTICATION_REQUIRED,
        "Proxy Authentication Required",
    );
    resp.headers_mut().insert(
        http::header::PROXY_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"AOProxy\""),
    );
    resp
}

/// 空响应体，用于 CONNECT 的 200 应答。
pub fn empty_body() -> ProxyBody {
    Full::new(Bytes::new()).map_err(|never| match never {}).boxed()
}

/// 把上游响应转成下游响应：状态码照抄，头部剥 hop-by-hop，响应体装箱流式透传。
fn relay_response(upstream_resp: Response<Incoming>) -> Response<ProxyBody> {
    let (parts, body) = upstream_resp.into_parts();
    let mut resp = Response::new(body.boxed());
    *resp.status_mut() = parts.status;
    *resp.version_mut() = http::Version::HTTP_11;
    *resp.headers_mut() = strip_hop_by_hop(&parts.headers);
    resp
}

// ─────────────── 首部 ───────────────

/// Hop-by-hop 头（RFC 9110 §7.6.1）——只对单跳有意义，不能转发。
///
/// `proxy-authorization` 也在内：它是客户端给本代理的凭据，绝不能泄露给上游。
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "transfer-encoding",
    "upgrade",
];

/// 某个首部的逗号分隔列表里有没有这一项（不分大小写）。
fn header_lists(headers: &HeaderMap, name: http::HeaderName, item: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case(item))
}

fn wants_websocket(headers: &HeaderMap) -> bool {
    header_lists(headers, CONNECTION, "upgrade") && header_lists(headers, UPGRADE, "websocket")
}

fn set_websocket_upgrade(headers: &mut HeaderMap) {
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
}

/// 剥掉 hop-by-hop 头，以及 `Connection:` 里点名的扩展头。
///
/// 分块传输的消息若还写着 `Content-Length`，以分块为准（RFC 9112 §6.3），那个长度也剥掉：
/// 照抄的话，对端会按它把正文截短。
///
/// 用 `append` 而非 `insert`，多值头（`Set-Cookie`、`Via` 等）不会被压成一条。
fn strip_hop_by_hop(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    let chunked = headers.contains_key(TRANSFER_ENCODING);
    for (name, value) in headers {
        if chunked && name == CONTENT_LENGTH {
            continue;
        }
        // HeaderName 本来就是小写。
        if HOP_BY_HOP.contains(&name.as_str()) || header_lists(headers, CONNECTION, name.as_str())
        {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// 生成 `Host` 头的值：端口是该 scheme 的默认端口时省略，IPv6 字面量补方括号。
fn host_header(host: &str, port: u16, default_port: u16) -> String {
    let full = join_host_port(host, port);
    if port == default_port {
        full[..full.len() - port.to_string().len() - 1].to_owned()
    } else {
        full
    }
}

/// 覆写 `Host` 头。取值非法（含控制字符等）时保持原样，不让一个坏头把请求整条毁掉。
fn set_host(headers: &mut HeaderMap, host: &str) {
    if let Ok(value) = HeaderValue::from_str(host) {
        headers.insert(http::header::HOST, value);
    }
}

/// 响应是否为 SSE 流，仅用于日志标注。
fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

/// 去掉查询串，只留路径。
///
/// 日志一律只记路径：查询串里可能带着 API key（`?key=…`），写进日志就等于泄密。
fn path_only(path_and_query: &str) -> &str {
    path_and_query
        .split_once('?')
        .map_or(path_and_query, |(path, _)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hop_by_hop_and_connection_listed_headers_are_dropped() {
        let mut headers = HeaderMap::new();
        headers.insert("connection", HeaderValue::from_static("close, x-custom"));
        headers.insert("proxy-authorization", HeaderValue::from_static("Basic xx"));
        headers.insert("x-custom", HeaderValue::from_static("1"));
        headers.insert("authorization", HeaderValue::from_static("Bearer token"));
        headers.append("via", HeaderValue::from_static("1.1 a"));
        headers.append("via", HeaderValue::from_static("1.1 b"));

        let out = strip_hop_by_hop(&headers);
        assert!(out.get("connection").is_none());
        assert!(out.get("proxy-authorization").is_none());
        assert!(out.get("x-custom").is_none());
        // 业务头原样保留
        assert_eq!(out.get("authorization").unwrap(), "Bearer token");
        assert_eq!(out.get_all("via").iter().count(), 2);
    }

    #[test]
    fn host_header_omits_default_port() {
        assert_eq!(host_header("api.example.com", 443, 443), "api.example.com");
        assert_eq!(
            host_header("api.example.com", 8443, 443),
            "api.example.com:8443"
        );
        assert_eq!(host_header("::1", 8080, 80), "[::1]:8080");
    }

    #[test]
    fn path_only_drops_query() {
        assert_eq!(path_only("/v1/messages?key=secret"), "/v1/messages");
        assert_eq!(path_only("/v1/messages"), "/v1/messages");
    }
}
