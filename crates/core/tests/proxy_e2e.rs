//! 端到端测试：真的绑端口、真的把协议走一遍。
//!
//! 单元测试覆盖的是解析与校验这类纯函数，握手顺序、头部清洗、隧道转发这些
//! 只有把字节送上线才能验证。这里的做法是：起一个只会回 200 的原始服务器
//! （或回显服务器）当上游，起一条真规则当代理，然后用手写的字节流当客户端。
//!
//! 监听地址一律写 `127.0.0.1:0`，端口由内核分配，靠 [`Bound::local_addr`] 取回，
//! 所以并行跑多少个用例都不会撞端口。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use aoproxy_core::engine::listener;
use aoproxy_core::status::StatsSnapshot;
use aoproxy_core::{
    AuthConfig, AuthKind, Config, Engine, Mode, Rule, Stats, Upstream, UpstreamKind,
};

// ─────────────── 测试替身 ───────────────

/// 原始服务器收到的请求头原文，按到达顺序排列。
type Recorded = Arc<Mutex<Vec<String>>>;

/// 一个只会回固定 200 的上游：把每条请求的头部整段记下来供断言。
async fn spawn_origin() -> (SocketAddr, Recorded) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind origin");
    serve_origin(listener)
}

/// 同 [`spawn_origin`]，但监听在 IPv6 回环上。本机没有 IPv6 时返回 `None`，用例据此跳过。
async fn spawn_origin_v6() -> Option<(SocketAddr, Recorded)> {
    let listener = TcpListener::bind(("::1", 0)).await.ok()?;
    Some(serve_origin(listener))
}

fn serve_origin(listener: TcpListener) -> (SocketAddr, Recorded) {
    let addr = listener.local_addr().expect("origin addr");
    let recorded: Recorded = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&recorded);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let sink = Arc::clone(&sink);
            tokio::spawn(async move {
                // 先记后回：测试读到响应时，头部一定已经入表。
                if let Some(head) = read_head(&mut stream).await {
                    sink.lock().push(head);
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                    .await;
                let _ = stream.flush().await;
            });
        }
    });

    (addr, recorded)
}

/// 回显服务器：原样写回收到的字节，用来验证隧道双向通。
async fn spawn_echo() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind echo");
    let addr = listener.local_addr().expect("echo addr");

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 || stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    addr
}

/// 一个假的上游 HTTP 代理：读完 CONNECT 请求头就回 200，并把 `greeting` 与应答放在
/// 同一次写里发出——模拟服务端先说话的协议（SSH、SMTP）在隧道建好的瞬间就送来数据。
/// 之后原样回显。收到的请求头记下来供断言。
async fn spawn_http_upstream(greeting: &'static [u8]) -> (SocketAddr, Recorded) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind upstream");
    let addr = listener.local_addr().expect("upstream addr");
    let recorded: Recorded = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&recorded);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let sink = Arc::clone(&sink);
            tokio::spawn(async move {
                let Some(head) = read_head(&mut stream).await else {
                    return;
                };
                sink.lock().push(head);
                let mut reply = b"HTTP/1.1 200 Connection established\r\n\r\n".to_vec();
                reply.extend_from_slice(greeting);
                if stream.write_all(&reply).await.is_err() {
                    return;
                }
                let mut buf = [0u8; 1024];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 || stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    (addr, recorded)
}

fn http_upstream(addr: SocketAddr) -> Upstream {
    Upstream {
        kind: UpstreamKind::Http,
        address: Some(addr.to_string()),
        username: None,
        password: None,
    }
}

/// 等到所有连接都结算完毕，返回那时的统计。
///
/// 连接关闭后的结算发生在处理任务里，与测试任务并发，不能关完立刻去读。
async fn settled(stats: &Stats) -> StatsSnapshot {
    for _ in 0..100 {
        let snap = stats.snapshot();
        if snap.active == 0 {
            return snap;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("连接迟迟没有结算：{:?}", stats.snapshot());
}

/// 读到空行为止，返回请求头（或响应头）原文。逐字节读，测试里够用。
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while stream.read(&mut byte).await.ok()? == 1 {
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return Some(String::from_utf8_lossy(&buf).into_owned());
        }
        if buf.len() > 8192 {
            break;
        }
    }
    None
}

// ─────────────── 规则与客户端 ───────────────

fn base_rule(mode: Mode) -> Rule {
    Rule {
        id: "e2e".to_owned(),
        name: "e2e".to_owned(),
        enabled: true,
        mode,
        listen: "127.0.0.1:0".to_owned(),
        target: None,
        upstream: Upstream::default(),
        tls: None,
        auth: AuthConfig::default(),
    }
}

fn basic_auth(user: &str, pass: &str) -> AuthConfig {
    AuthConfig {
        kind: AuthKind::Basic,
        username: Some(user.to_owned()),
        password: Some(pass.to_owned()),
        token: None,
    }
}

fn token_auth(token: &str) -> AuthConfig {
    AuthConfig {
        kind: AuthKind::Token,
        username: None,
        password: None,
        token: Some(token.to_owned()),
    }
}

/// 启动一条规则，返回真实监听地址、统计与取消令牌（用例结束时取消即停）。
async fn start(rule: Rule) -> (SocketAddr, Arc<Stats>, CancellationToken) {
    let bound = listener::bind(&rule).await.expect("bind rule");
    let addr = bound.local_addr().expect("rule addr");
    let stats = Arc::new(Stats::new());
    let cancel = CancellationToken::new();
    tokio::spawn(listener::serve(
        bound,
        rule,
        Arc::clone(&stats),
        cancel.clone(),
        CancellationToken::new(),
    ));
    (addr, stats, cancel)
}

/// 发一段原始请求，读回整条响应。请求里都带 `connection: close`，读到 EOF 即完整。
async fn round_trip(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect proxy");
    stream.write_all(request.as_bytes()).await.expect("write request");
    stream.flush().await.expect("flush");
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.expect("read response");
    String::from_utf8_lossy(&resp).into_owned()
}

/// 让时钟一下子走过 `by`，到点的定时器随即触发。
///
/// 只在走表的那一瞬暂停时钟：一直暂停的话，运行时一空闲就快进到下一个定时器，而套接字
/// 上的数据是真实 IO，不一定来得及送到（Windows 的回环尤其如此），测试时好时坏。
async fn skip_time(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

/// 等 `future` 完成，至多等 10 秒真实时间。
async fn soon<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .unwrap_or_else(|_| panic!("等不到：{what}"))
}

/// 上游收到的第一条请求头，小写化后便于断言。
fn first_head(recorded: &Recorded) -> String {
    let guard = recorded.lock();
    assert!(!guard.is_empty(), "上游没有收到任何请求");
    guard[0].to_ascii_lowercase()
}

// ─────────────── 反向代理 ───────────────

/// 反向代理的核心契约：`Host` 换成目标的，路径照抄，而客户端发给 AI 服务的
/// 凭据（`Authorization` / `x-api-key`）必须原封不动地到达上游。
#[tokio::test]
async fn reverse_rewrites_host_and_passes_api_key_through() {
    let (origin, recorded) = spawn_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, stats, cancel) = start(rule).await;

    let resp = round_trip(
        proxy,
        "GET /v1/messages HTTP/1.1\r\n\
         host: proxy.local\r\n\
         authorization: Bearer sk-test\r\n\
         x-api-key: sk-test\r\n\
         connection: close\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");

    let head = first_head(&recorded);
    assert!(head.starts_with("get /v1/messages http/1.1"), "{head}");
    assert!(head.contains(&format!("host: {origin}")), "{head}");
    assert!(head.contains("authorization: bearer sk-test"), "{head}");
    assert!(head.contains("x-api-key: sk-test"), "{head}");

    let snap = stats.snapshot();
    assert_eq!(snap.total, 1);
    assert_eq!(snap.auth_failures, 0);

    cancel.cancel();
}

/// 目标自带基路径时，请求路径接在它后面。
#[tokio::test]
async fn reverse_prefixes_target_base_path() {
    let (origin, recorded) = spawn_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}/api"));
    let (proxy, _stats, cancel) = start(rule).await;

    let resp = round_trip(
        proxy,
        "GET /v1/messages?stream=true HTTP/1.1\r\nhost: p\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(
        first_head(&recorded).starts_with("get /api/v1/messages?stream=true http/1.1"),
        "{}",
        first_head(&recorded)
    );

    cancel.cancel();
}

/// 令牌命中就剥掉再转发；不命中回 404，且请求根本不会到上游。
#[tokio::test]
async fn reverse_strips_path_token_and_hides_mismatch_as_404() {
    let (origin, recorded) = spawn_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    rule.auth = token_auth("tok123");
    let (proxy, stats, cancel) = start(rule).await;

    let ok = round_trip(
        proxy,
        "GET /tok123/v1/messages HTTP/1.1\r\nhost: p\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(
        first_head(&recorded).starts_with("get /v1/messages http/1.1"),
        "{}",
        first_head(&recorded)
    );

    let bad = round_trip(
        proxy,
        "GET /wrong/v1/messages HTTP/1.1\r\nhost: p\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(bad.starts_with("HTTP/1.1 404"), "{bad}");
    // 令牌不对的请求不应越过代理
    assert_eq!(recorded.lock().len(), 1);
    assert_eq!(stats.snapshot().auth_failures, 1);

    cancel.cancel();
}

/// Basic 认证走 `Proxy-Authorization`：失败回 407 并带质询头，
/// 成功后这个头作为 hop-by-hop 被剥掉，不会泄给上游。
#[tokio::test]
async fn reverse_basic_auth_challenges_then_strips_proxy_authorization() {
    let (origin, recorded) = spawn_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    rule.auth = basic_auth("alice", "s3cret");
    let (proxy, stats, cancel) = start(rule).await;

    let denied = round_trip(proxy, "GET /v1 HTTP/1.1\r\nhost: p\r\nconnection: close\r\n\r\n").await;
    let lower = denied.to_ascii_lowercase();
    assert!(denied.starts_with("HTTP/1.1 407"), "{denied}");
    assert!(
        lower.contains("proxy-authenticate: basic realm=\"aoproxy\""),
        "{denied}"
    );
    assert!(recorded.lock().is_empty(), "未认证的请求不应到达上游");

    let cred = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
    let ok = round_trip(
        proxy,
        &format!(
            "GET /v1 HTTP/1.1\r\nhost: p\r\nproxy-authorization: Basic {cred}\r\nconnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(
        !first_head(&recorded).contains("proxy-authorization"),
        "代理自己的凭据泄给了上游"
    );
    assert_eq!(stats.snapshot().auth_failures, 1);

    cancel.cancel();
}

// ─────────────── 正向代理：HTTP ───────────────

/// 绝对形式请求要改写成 origin-form 再发给上游。
#[tokio::test]
async fn forward_absolute_form_reaches_origin() {
    let (origin, recorded) = spawn_origin().await;
    let (proxy, _stats, cancel) = start(base_rule(Mode::Forward)).await;

    let resp = round_trip(
        proxy,
        &format!(
            "GET http://{origin}/v1/models HTTP/1.1\r\nhost: {origin}\r\nconnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(
        first_head(&recorded).starts_with("get /v1/models http/1.1"),
        "{}",
        first_head(&recorded)
    );

    cancel.cancel();
}

/// 把代理端口当普通服务器用（origin-form 请求）应当被拒，而不是当成转发。
#[tokio::test]
async fn forward_rejects_origin_form_request() {
    let (proxy, _stats, cancel) = start(base_rule(Mode::Forward)).await;

    let resp = round_trip(proxy, "GET /v1/models HTTP/1.1\r\nhost: p\r\nconnection: close\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");

    cancel.cancel();
}

#[tokio::test]
async fn forward_http_proxy_requires_basic_auth() {
    let (origin, recorded) = spawn_origin().await;
    let mut rule = base_rule(Mode::Forward);
    rule.auth = basic_auth("alice", "s3cret");
    let (proxy, stats, cancel) = start(rule).await;

    let denied = round_trip(
        proxy,
        &format!("GET http://{origin}/v1 HTTP/1.1\r\nhost: {origin}\r\nconnection: close\r\n\r\n"),
    )
    .await;
    assert!(denied.starts_with("HTTP/1.1 407"), "{denied}");
    assert!(recorded.lock().is_empty());
    assert_eq!(stats.snapshot().auth_failures, 1);

    let cred = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
    let ok = round_trip(
        proxy,
        &format!(
            "GET http://{origin}/v1 HTTP/1.1\r\nhost: {origin}\r\nproxy-authorization: Basic {cred}\r\nconnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");

    cancel.cancel();
}

/// CONNECT 隧道：200 之后的字节属于隧道，双向都要通。
#[tokio::test]
async fn forward_connect_tunnel_relays_both_directions() {
    let echo = spawn_echo().await;
    let (proxy, _stats, cancel) = start(base_rule(Mode::Forward)).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(format!("CONNECT {echo} HTTP/1.1\r\nhost: {echo}\r\n\r\n").as_bytes())
        .await
        .expect("write CONNECT");
    let head = read_head(&mut s).await.expect("read CONNECT response");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    s.write_all(b"ping").await.expect("write tunnel");
    let mut back = [0u8; 4];
    s.read_exact(&mut back).await.expect("read tunnel");
    assert_eq!(&back, b"ping");

    cancel.cancel();
}

// ─────────────── 正向代理：SOCKS5 ───────────────

/// 完整走一遍 RFC 1928 + RFC 1929：方法协商 → 用户名密码 → CONNECT → 隧道。
#[tokio::test]
async fn forward_socks5_tunnel_with_username_password() {
    let echo = spawn_echo().await;
    let mut rule = base_rule(Mode::Forward);
    rule.auth = basic_auth("u", "p");
    let (proxy, _stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");

    // 方法协商：只报 0x02（用户名密码）
    s.write_all(&[0x05, 0x01, 0x02]).await.expect("greet");
    let mut two = [0u8; 2];
    s.read_exact(&mut two).await.expect("method reply");
    assert_eq!(two, [0x05, 0x02]);

    // RFC 1929 子协商
    s.write_all(&[0x01, 1, b'u', 1, b'p']).await.expect("auth");
    s.read_exact(&mut two).await.expect("auth reply");
    assert_eq!(two, [0x01, 0x00]);

    // CONNECT 127.0.0.1:echo_port（atyp 0x01）
    let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
    req.extend_from_slice(&echo.port().to_be_bytes());
    s.write_all(&req).await.expect("socks request");
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).await.expect("socks reply");
    assert_eq!(reply[0], 0x05);
    assert_eq!(reply[1], 0x00, "SOCKS5 应答码不为成功");

    s.write_all(b"pong").await.expect("write tunnel");
    let mut back = [0u8; 4];
    s.read_exact(&mut back).await.expect("read tunnel");
    assert_eq!(&back, b"pong");

    cancel.cancel();
}

/// 域名形式的目标（atyp 0x03）由出站侧解析。
#[tokio::test]
async fn forward_socks5_accepts_domain_atyp() {
    let echo = spawn_echo().await;
    let (proxy, _stats, cancel) = start(base_rule(Mode::Forward)).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(&[0x05, 0x01, 0x00]).await.expect("greet");
    let mut two = [0u8; 2];
    s.read_exact(&mut two).await.expect("method reply");
    assert_eq!(two, [0x05, 0x00]);

    let name = b"127.0.0.1";
    let mut req = vec![0x05, 0x01, 0x00, 0x03, name.len() as u8];
    req.extend_from_slice(name);
    req.extend_from_slice(&echo.port().to_be_bytes());
    s.write_all(&req).await.expect("socks request");
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).await.expect("socks reply");
    assert_eq!(reply[1], 0x00);

    s.write_all(b"abc").await.expect("write tunnel");
    let mut back = [0u8; 3];
    s.read_exact(&mut back).await.expect("read tunnel");
    assert_eq!(&back, b"abc");

    cancel.cancel();
}

/// 密码不对时回 `[0x01, 0x01]`（RFC 1929 的失败应答），并计入认证失败。
#[tokio::test]
async fn forward_socks5_rejects_wrong_password() {
    let mut rule = base_rule(Mode::Forward);
    rule.auth = basic_auth("u", "p");
    let (proxy, stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(&[0x05, 0x01, 0x02]).await.expect("greet");
    let mut two = [0u8; 2];
    s.read_exact(&mut two).await.expect("method reply");
    assert_eq!(two, [0x05, 0x02]);

    s.write_all(&[0x01, 1, b'u', 1, b'X']).await.expect("auth");
    s.read_exact(&mut two).await.expect("auth reply");
    assert_eq!(two, [0x01, 0x01]);
    assert_eq!(stats.snapshot().auth_failures, 1);

    cancel.cancel();
}

/// 要求认证的规则不接受"无认证"方法，回 0xFF 让客户端自己放弃。
#[tokio::test]
async fn forward_socks5_refuses_no_auth_when_credentials_required() {
    let mut rule = base_rule(Mode::Forward);
    rule.auth = basic_auth("u", "p");
    let (proxy, _stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(&[0x05, 0x01, 0x00]).await.expect("greet");
    let mut two = [0u8; 2];
    s.read_exact(&mut two).await.expect("method reply");
    assert_eq!(two, [0x05, 0xFF]);

    cancel.cancel();
}

/// 只支持 CONNECT；BIND / UDP ASSOCIATE 回 0x07。
#[tokio::test]
async fn forward_socks5_rejects_unsupported_command() {
    let (proxy, _stats, cancel) = start(base_rule(Mode::Forward)).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(&[0x05, 0x01, 0x00]).await.expect("greet");
    let mut two = [0u8; 2];
    s.read_exact(&mut two).await.expect("method reply");

    // cmd 0x02 = BIND
    s.write_all(&[0x05, 0x02, 0x00, 0x01, 127, 0, 0, 1, 0x00, 0x50])
        .await
        .expect("socks request");
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).await.expect("socks reply");
    assert_eq!(reply[1], 0x07);

    cancel.cancel();
}

// ─────────────── 生命周期 ───────────────

/// 端口被占用必须当场报错，而不是事后从日志里找。
#[tokio::test]
async fn bind_reports_port_in_use() {
    let (addr, _stats, cancel) = start(base_rule(Mode::Forward)).await;

    let mut second = base_rule(Mode::Forward);
    second.id = "second".to_owned();
    second.listen = addr.to_string();
    assert!(
        matches!(
            listener::bind(&second).await,
            Err(aoproxy_core::Error::Bind { .. })
        ),
        "占用端口的第二次绑定应当失败"
    );

    cancel.cancel();
}

/// 取消只停止接受新连接：令牌取消后端口上再也连不上。
#[tokio::test]
async fn cancel_stops_accepting_new_connections() {
    let echo = spawn_echo().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{echo}"));
    let (proxy, _stats, cancel) = start(rule).await;

    // 先确认端口确实在服务
    TcpStream::connect(proxy).await.expect("first connect");

    cancel.cancel();
    // 让 accept 循环跑到 cancelled 分支并释放监听套接字
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        if TcpStream::connect(proxy).await.is_err() {
            return;
        }
    }
    panic!("取消后端口仍在接受连接");
}

/// 连上之后一个字节都不发的连接，握手时限一到就被关掉，不能一直占着文件描述符。
#[tokio::test]
async fn silent_connection_is_closed_after_handshake_timeout() {
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some("http://127.0.0.1:1".to_owned());
    let (proxy, stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    // 等规则接下连接、开始计时。
    soon("连接被接受", async {
        while stats.snapshot().total == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    skip_time(Duration::from_secs(61)).await;
    let mut buf = [0u8; 1];
    let read = soon("连接被关掉", s.read(&mut buf)).await;
    // 服务端关闭后读到 EOF；个别平台上是连接被重置，同样说明它被关掉了。
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    assert_eq!(settled(&stats).await.active, 0);

    cancel.cancel();
}

// ─────────────── 统计 ───────────────

/// CONNECT 隧道开着的时候这条连接算活跃，隧道里的字节计入流量——客户端以 RST
/// 粗暴断开时也一样。
///
/// 隧道是 hyper 升级出来的：统计若在升级那一刻就结算，隧道还在传数据，活跃数已经
/// 归零；而 `copy_bidirectional` 出错时不给部分计数，被重置的隧道流量会整段丢失。
#[tokio::test]
async fn forward_connect_tunnel_is_active_and_counted_until_closed() {
    let echo = spawn_echo().await;
    let (proxy, stats, cancel) = start(base_rule(Mode::Forward)).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(format!("CONNECT {echo} HTTP/1.1\r\nhost: {echo}\r\n\r\n").as_bytes())
        .await
        .expect("write CONNECT");
    let head = read_head(&mut s).await.expect("read CONNECT response");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let payload = [0x5au8; 4096];
    s.write_all(&payload).await.expect("write tunnel");
    let mut back = vec![0u8; payload.len()];
    s.read_exact(&mut back).await.expect("read tunnel");
    assert_eq!(stats.snapshot().active, 1, "隧道还开着，连接却已不算活跃");

    // linger 置 0 再关：内核发 RST 而不是 FIN。
    s.set_zero_linger().expect("set linger");
    drop(s);

    let snap = settled(&stats).await;
    let n = payload.len() as u64;
    assert!(snap.bytes_up >= n, "上行只记了 {} 字节，隧道里送了 {n}", snap.bytes_up);
    assert!(snap.bytes_down >= n, "下行只记了 {} 字节，隧道里回了 {n}", snap.bytes_down);

    cancel.cancel();
}

// ─────────────── 关掉规则与隧道 ───────────────

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port()
}

/// 经这条正向规则建一条 CONNECT 隧道，并确认它通着。
async fn open_connect(proxy: &str, target: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(format!("CONNECT {target} HTTP/1.1\r\nhost: {target}\r\n\r\n").as_bytes())
        .await
        .expect("write CONNECT");
    let head = read_head(&mut s).await.expect("CONNECT response");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(tunnel_works(&mut s).await);
    s
}

async fn open_socks5(proxy: &str, target: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"\x05\x01\x00").await.expect("greeting");
    let mut method = [0u8; 2];
    s.read_exact(&mut method).await.expect("method");
    let mut request = vec![5, 1, 0, 1, 127, 0, 0, 1];
    request.extend(target.port().to_be_bytes());
    s.write_all(&request).await.expect("request");
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).await.expect("reply");
    assert_eq!(reply[1], 0, "{reply:?}");
    assert!(tunnel_works(&mut s).await);
    s
}

/// 送一段数据看对端回不回得来。
async fn tunnel_works(s: &mut TcpStream) -> bool {
    let mut back = [0u8; 4];
    s.write_all(b"ping").await.is_ok()
        && matches!(
            tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut back)).await,
            Ok(Ok(_))
        )
}

async fn is_cut(s: &mut TcpStream) -> bool {
    let read = tokio::time::timeout(Duration::from_secs(2), s.read(&mut [0u8; 1])).await;
    matches!(read, Ok(Ok(0) | Err(_)))
}

/// 关掉或删除规则立即切断隧道，包括改动规则之前就建立的；改动规则与退出程序则不切。
#[tokio::test]
async fn switching_off_cuts_tunnels_but_editing_does_not() {
    let echo = spawn_echo().await;
    let mut rule = base_rule(Mode::Forward);
    rule.listen = format!("127.0.0.1:{}", free_port());
    let id = rule.id.clone();
    let engine = Engine::new(Config { rules: vec![rule.clone()], ..Config::default_empty() });
    assert!(engine.start_enabled().await.is_empty());

    let mut before_edit = open_connect(&rule.listen, echo).await;
    rule.listen = format!("127.0.0.1:{}", free_port());
    engine.upsert_rule(rule.clone()).await.expect("edit");
    assert!(tunnel_works(&mut before_edit).await, "改动规则不该断开隧道");

    let mut connect = open_connect(&rule.listen, echo).await;
    let mut socks = open_socks5(&rule.listen, echo).await;
    engine.set_rule_enabled(&id, false).await.expect("switch off");
    for s in [&mut before_edit, &mut connect, &mut socks] {
        assert!(is_cut(s).await, "关掉规则后隧道还通着");
    }
    assert_eq!(engine.active_connections(), 0);

    // 再打开之后隧道照常可用，退出时留给 drain 去等。
    engine.set_rule_enabled(&id, true).await.expect("switch on");
    let mut again = open_connect(&rule.listen, echo).await;
    engine.stop_all().await;
    assert!(tunnel_works(&mut again).await, "退出时应当让隧道收尾");

    engine.remove_rule(&id).await.expect("remove");
    assert!(is_cut(&mut again).await, "删除规则后隧道还通着");
}

/// WebSocket 也是隧道；普通响应则传完为止。
#[tokio::test]
async fn switching_off_cuts_websockets_but_finishes_responses() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let ws_origin = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        read_head(&mut stream).await.expect("head");
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\r\nhi")
            .await
            .expect("101");
        let _ = stream.read(&mut [0u8; 1]).await;
    });
    let (slow_origin, release) = spawn_slow_origin().await;
    let reverse = |id: &str, target: SocketAddr| Rule {
        id: id.to_owned(),
        listen: format!("127.0.0.1:{}", free_port()),
        target: Some(format!("http://{target}")),
        ..base_rule(Mode::Reverse)
    };
    let rules = vec![reverse("ws", ws_origin), reverse("slow", slow_origin)];
    let engine = Engine::new(Config { rules: rules.clone(), ..Config::default_empty() });
    assert!(engine.start_enabled().await.is_empty());

    let mut ws = TcpStream::connect(&rules[0].listen).await.expect("connect");
    ws.write_all(b"GET / HTTP/1.1\r\nhost: p\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\r\n")
        .await
        .expect("write");
    read_head(&mut ws).await.expect("101");
    ws.read_exact(&mut [0u8; 2]).await.expect("early data");

    let mut slow = TcpStream::connect(&rules[1].listen).await.expect("connect");
    slow.write_all(b"GET / HTTP/1.1\r\nhost: p\r\n\r\n").await.expect("write");
    read_head(&mut slow).await.expect("head");
    slow.read_exact(&mut [0u8; 5]).await.expect("first chunk");

    engine.set_all_enabled(false).await;
    assert!(is_cut(&mut ws).await, "关掉规则后 WebSocket 还通着");
    release.notify_waiters();
    let mut rest = Vec::new();
    soon("响应传完", slow.read_to_end(&mut rest)).await.expect("rest");
    assert_eq!(rest, b"final");
}

// ─────────────── 上游：HTTP CONNECT ───────────────

/// 上游把 200 应答和隧道里的首批数据放在同一个包里发来时，那批数据不能在读应答头
/// 的时候被一起吞掉。
#[tokio::test]
async fn http_upstream_keeps_bytes_sent_along_with_connect_reply() {
    let (upstream, _recorded) = spawn_http_upstream(b"HELLO").await;
    let mut rule = base_rule(Mode::Forward);
    rule.upstream = http_upstream(upstream);
    let (proxy, _stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"CONNECT example.com:22 HTTP/1.1\r\nhost: example.com:22\r\n\r\n")
        .await
        .expect("write CONNECT");
    let head = read_head(&mut s).await.expect("read CONNECT response");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let mut greeting = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(2), s.read_exact(&mut greeting))
        .await
        .expect("上游随应答一起发来的数据丢了")
        .expect("read tunnel");
    assert_eq!(&greeting, b"HELLO");

    cancel.cancel();
}

/// IPv6 字面量目标经 HTTP 上游转发时，CONNECT 请求行与 Host 里的地址必须带方括号，
/// 否则 `::1:443` 这种写法上游无从分辨哪段是端口。
#[tokio::test]
async fn http_upstream_brackets_ipv6_connect_target() {
    let (upstream, recorded) = spawn_http_upstream(b"").await;
    let mut rule = base_rule(Mode::Forward);
    rule.upstream = http_upstream(upstream);
    let (proxy, _stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"CONNECT [::1]:443 HTTP/1.1\r\nhost: [::1]:443\r\n\r\n")
        .await
        .expect("write CONNECT");
    let head = read_head(&mut s).await.expect("read CONNECT response");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let sent = first_head(&recorded);
    assert!(sent.starts_with("connect [::1]:443 http/1.1\r\n"), "{sent}");
    assert!(sent.contains("\r\nhost: [::1]:443\r\n"), "{sent}");

    cancel.cancel();
}

// ─────────────── 正向代理：IPv6 ───────────────

/// 绝对形式请求的目标是 IPv6 字面量时，`http://[::1]:port/` 里的方括号只属于 URL 语法，
/// 拨号用的主机名得去掉它们。
#[tokio::test]
async fn forward_absolute_form_reaches_ipv6_origin() {
    let Some((origin, recorded)) = spawn_origin_v6().await else {
        eprintln!("本机没有 IPv6 回环，跳过");
        return;
    };
    let (proxy, _stats, cancel) = start(base_rule(Mode::Forward)).await;

    let resp = round_trip(
        proxy,
        &format!("GET http://{origin}/v1/models HTTP/1.1\r\nhost: {origin}\r\nconnection: close\r\n\r\n"),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(first_head(&recorded).contains(&format!("host: {origin}")), "{}", first_head(&recorded));

    cancel.cancel();
}

// ─────────────── 规则停止后的已有连接 ───────────────

/// 一个按需放行响应体的上游：先送出第一块，收到通知后再送完。
async fn spawn_slow_origin() -> (SocketAddr, Arc<tokio::sync::Notify>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind origin");
    let addr = listener.local_addr().expect("origin addr");
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::clone(&release);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                read_head(&mut stream).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 10\r\n\r\nfirst")
                    .await;
                gate.notified().await;
                let _ = stream.write_all(b"final").await;
            });
        }
    });
    (addr, release)
}

/// 规则停止（改令牌、换上游、删除同理）时：正在传的响应传完，随后连接关闭，
/// 不再在旧规则下服务新请求。
#[tokio::test]
async fn cancel_finishes_current_response_then_closes_connection() {
    let (origin, release) = spawn_slow_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"GET /1 HTTP/1.1\r\nhost: p\r\n\r\n").await.expect("write");
    read_head(&mut s).await.expect("response head");
    let mut first = [0u8; 5];
    s.read_exact(&mut first).await.expect("first chunk");
    // 传输途中流量就该在走，而不是等连接关闭才入账。
    assert!(stats.snapshot().bytes_down > 0, "{:?}", stats.snapshot());

    cancel.cancel();
    tokio::time::sleep(Duration::from_millis(50)).await;
    // 赶在当前响应结束之前塞进第二个请求，它不该被服务。
    let _ = s.write_all(b"GET /2 HTTP/1.1\r\nhost: p\r\n\r\n").await;
    release.notify_waiters();

    let mut rest = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut rest))
        .await
        .expect("连接没有关闭");
    assert_eq!(rest, b"final");
    assert_eq!(settled(&stats).await.errors, 0);
}

/// 空闲的长连接在规则停止时立即关闭。
#[tokio::test]
async fn cancel_closes_idle_keep_alive_connection() {
    let (origin, _) = spawn_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, _stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"GET / HTTP/1.1\r\nhost: p\r\n\r\n").await.expect("write");
    read_head(&mut s).await.expect("response head");
    let mut body = [0u8; 2];
    s.read_exact(&mut body).await.expect("body");

    cancel.cancel();
    let read = tokio::time::timeout(Duration::from_secs(5), s.read(&mut body)).await;
    assert!(matches!(read, Ok(Ok(0) | Err(_))), "{read:?}");
}

/// 服务过请求的长连接空闲到时限被关掉，是正常收尾，不计入错误。
#[tokio::test]
async fn idle_keep_alive_timeout_is_not_an_error() {
    let (origin, _) = spawn_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"GET / HTTP/1.1\r\nhost: p\r\n\r\n").await.expect("write");
    let head = read_head(&mut s).await.expect("response head");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let mut body = [0u8; 2];
    s.read_exact(&mut body).await.expect("body");
    tokio::time::sleep(Duration::from_millis(50)).await; // 等它开始为下一条请求计时
    skip_time(Duration::from_secs(61)).await;
    assert_eq!(soon("空闲连接被关掉", s.read(&mut body)).await.expect("eof"), 0);
    assert_eq!(settled(&stats).await.errors, 0);
    cancel.cancel();
}

/// 还没建好的连接不能拖住停止：退出时要等的只有正在传输的响应。
#[tokio::test]
async fn cancel_drops_connections_still_being_set_up() {
    let (silent, _accepted) = spawn_silent().await;
    let mut rule = base_rule(Mode::Forward);
    rule.upstream = http_upstream(silent); // 拨号会一直停在等 CONNECT 应答上
    let (proxy, stats, cancel) = start(rule).await;

    let mut conns = Vec::new();
    for partial in [
        &b"GET http://h/ HTTP/1.1\r\nhos"[..],           // 请求头发了一半
        b"\x05",                                         // SOCKS5 协商了一半
        b"\x05\x01\x00\x05\x01\x00\x01\x7f\x00\x00\x01\x00\x50", // SOCKS5 正在拨号
        b"CONNECT h:443 HTTP/1.1\r\nhost: h:443\r\n\r\n", // CONNECT 正在拨号
        b"GET http://h/ HTTP/1.1\r\nhost: h\r\n\r\n",     // 普通请求正在拨号
    ] {
        let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
        s.write_all(partial).await.expect("write");
        conns.push(s);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(stats.snapshot().active, 5);

    cancel.cancel();
    assert_eq!(settled(&stats).await.errors, 0);
    // 说完了请求的得到一句可以重试的应答，而不是断线。
    for s in &mut conns[3..] {
        let head = read_head(s).await.expect("response head");
        assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    }
}

// ─────────────── 上游不应答 ───────────────

/// 上游代理接了连接却一声不吭：限时之后要给客户端一个 504，而不是永远挂着。
#[tokio::test]
async fn stalled_upstream_times_out() {
    for kind in [UpstreamKind::Http, UpstreamKind::Https, UpstreamKind::Socks5] {
        let (addr, mut accepted) = spawn_silent().await;
        let mut rule = base_rule(Mode::Reverse);
        rule.target = Some("http://example.com".to_owned());
        rule.upstream = Upstream { kind, ..http_upstream(addr) };
        let (proxy, stats, cancel) = start(rule).await;

        let request = tokio::spawn(async move {
            round_trip(proxy, "GET / HTTP/1.1\r\nhost: p\r\nconnection: close\r\n\r\n").await
        });
        let _held = soon("上游接到连接", accepted.recv()).await;
        skip_time(Duration::from_secs(31)).await;
        let resp = soon("应答", request).await.expect("request");
        assert!(resp.starts_with("HTTP/1.1 504"), "{kind:?}: {resp}");
        assert_eq!(settled(&stats).await.errors, 1);
        cancel.cancel();
    }
}

/// 接受连接却从不说话的服务器，接到的连接经通道交出来（丢掉就关了）。
async fn spawn_silent() -> (SocketAddr, tokio::sync::mpsc::UnboundedReceiver<TcpStream>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind silent");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if tx.send(stream).is_err() {
                break;
            }
        }
    });
    (addr, rx)
}

// ─────────────── 错误应答 ───────────────

/// 请求体很大时，客户端也得把请求写完、收到错误应答，而不是在写到一半时被断开。
#[tokio::test]
async fn error_reply_survives_large_request_body() {
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some("http://127.0.0.1:1".to_owned());
    let (proxy, _stats, cancel) = start(rule).await;

    let body = vec![b'x'; 4 * 1024 * 1024];
    for _ in 0..10 {
        let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
        let head = format!(
            "POST /v1 HTTP/1.1\r\nhost: p\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        s.write_all(head.as_bytes()).await.expect("write head");
        s.write_all(&body).await.expect("请求体写到一半连接就断了");
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.expect("read response");
        assert!(resp.starts_with(b"HTTP/1.1 502"), "{}", String::from_utf8_lossy(&resp));
    }
    cancel.cancel();
}

/// 目标没等请求体传完就回了错误并断开（413、401 常这样）：客户端还在写，也得收得到。
#[tokio::test]
async fn early_reply_survives_a_long_upload() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let origin = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            read_head(&mut s).await;
            let _ = s
                .write_all(b"HTTP/1.1 413 Payload Too Large\r\ncontent-length: 3\r\nconnection: close\r\n\r\nbig")
                .await;
            // 只读一点就走，剩下的由代理替客户端读掉。
            let _ = s.read(&mut [0u8; 1024]).await;
            let _ = s.shutdown().await;
            // 没读完就关，对方收到的是重置。Windows 收到重置会丢掉已经到了、还没被读走的
            // 数据，代理再快也未必赶得上，所以给它一点时间；Linux 会留着，不必等。
            if cfg!(windows) {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    });
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, _stats, cancel) = start(rule).await;

    let body = vec![b'x'; 8 * 1024 * 1024];
    for _ in 0..10 {
        let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
        let head = format!(
            "POST /v1 HTTP/1.1\r\nhost: p\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        s.write_all(head.as_bytes()).await.expect("write head");
        s.write_all(&body).await.expect("请求体写到一半连接就断了");
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.expect("read response");
        assert!(!resp.is_empty(), "没有应答");
        assert!(resp.starts_with(b"HTTP/1.1 413"), "{}", String::from_utf8_lossy(&resp));
    }
    cancel.cancel();
}

/// 客户端说好先等 `100 Continue` 再传：请求注定失败时别叫它白传一遍。
#[tokio::test]
async fn failed_request_does_not_ask_for_the_body() {
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some("http://127.0.0.1:1".to_owned());
    let (proxy, _stats, cancel) = start(rule).await;
    let resp = soon(
        "应答",
        round_trip(
            proxy,
            "POST /v1 HTTP/1.1\r\nhost: p\r\nexpect: 100-continue\r\nconnection: close\r\ncontent-length: 1000000\r\n\r\n",
        ),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 502"), "{resp}");
    cancel.cancel();
}

/// 一个只应答一次的服务器：读完请求头，再把 `reply` 原样发出去，然后断开。
async fn spawn_reply(reply: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            read_head(&mut s).await;
            let _ = s.write_all(reply).await;
        }
    });
    addr
}

/// 分块的应答里多写了一个 `Content-Length`：以分块为准，不能照那个长度截短。
#[tokio::test]
async fn chunked_response_with_content_length_is_complete() {
    let origin = spawn_reply(
        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
    )
    .await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, _stats, cancel) = start(rule).await;
    let resp = round_trip(proxy, "GET / HTTP/1.1\r\nhost: p\r\nconnection: close\r\n\r\n").await;
    assert!(resp.contains("hello") && !resp.contains("content-length"), "{resp}");
    cancel.cancel();
}

/// 带分块请求体的 GET：请求体也要送到。
#[tokio::test]
async fn get_with_chunked_body_is_forwarded_whole() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let origin = listener.local_addr().expect("addr");
    let seen = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.expect("accept");
        read_head(&mut s).await.expect("head");
        let mut body = Vec::new();
        while !body.ends_with(b"0\r\n\r\n") {
            let mut buf = [0u8; 256];
            let n = s.read(&mut buf).await.expect("body");
            assert!(n > 0, "请求体没有送来");
            body.extend_from_slice(&buf[..n]);
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
        String::from_utf8_lossy(&body).into_owned()
    });
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, _stats, cancel) = start(rule).await;
    let resp = soon(
        "应答",
        round_trip(
            proxy,
            "GET /search HTTP/1.1\r\nhost: p\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n5\r\nquery\r\n0\r\n\r\n",
        ),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(seen.await.expect("origin").contains("query"));
    cancel.cancel();
}

/// 目标说到一半断开要记下来，界面才说得出是谁断的；客户端自己先走则不算错误。
#[tokio::test]
async fn cut_responses_are_recorded_but_client_aborts_are_not() {
    let origin = spawn_reply(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npartial").await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, stats, cancel) = start(rule).await;
    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"GET / HTTP/1.1\r\nhost: p\r\n\r\n").await.expect("write");
    let mut all = Vec::new();
    let _ = s.read_to_end(&mut all).await;
    let snap = settled(&stats).await;
    assert_eq!(snap.errors, 1);
    assert!(snap.last_failure.is_some());
    cancel.cancel();

    let (origin, release) = spawn_slow_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, stats, cancel) = start(rule).await;
    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"GET / HTTP/1.1\r\nhost: p\r\n\r\n").await.expect("write");
    read_head(&mut s).await.expect("response head");
    s.set_zero_linger().expect("set linger");
    drop(s);
    release.notify_waiters();
    assert_eq!(settled(&stats).await.errors, 0);
    cancel.cancel();
}

/// 反向规则的端口被填进 HTTPS_PROXY：给一句能看懂的话，且请求不到目标。
#[tokio::test]
async fn connect_to_reverse_rule_is_explained() {
    let (origin, recorded) = spawn_origin().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, _stats, cancel) = start(rule).await;

    let resp = round_trip(
        proxy,
        "CONNECT api.anthropic.com:443 HTTP/1.1\r\nhost: api.anthropic.com:443\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 405"), "{resp}");
    assert!(resp.contains("base URL"), "{resp}");
    assert!(recorded.lock().is_empty());
    cancel.cancel();
}

// ─────────────── WebSocket ───────────────

/// WebSocket 升级要两头都升级成功，之后双向通、计为活跃连接。
#[tokio::test]
async fn reverse_relays_websocket_upgrade() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let origin = listener.local_addr().expect("addr");
    let seen = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let head = read_head(&mut stream).await.expect("head");
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nconnection: Upgrade\r\nupgrade: websocket\r\nsec-websocket-accept: abc\r\n\r\nhi")
            .await
            .expect("101");
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).await.expect("frame");
        stream.write_all(&buf).await.expect("echo");
        head.to_ascii_lowercase()
    });

    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, stats, cancel) = start(rule).await;
    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(b"GET /ws HTTP/1.1\r\nhost: p\r\nconnection: keep-alive, Upgrade\r\nupgrade: websocket\r\nsec-websocket-key: k\r\n\r\n")
        .await
        .expect("write");
    let head = read_head(&mut s).await.expect("head").to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 101"), "{head}");
    assert!(head.contains("upgrade: websocket"), "{head}");
    assert!(head.contains("sec-websocket-accept: abc"), "{head}");

    let mut hi = [0u8; 2];
    s.read_exact(&mut hi).await.expect("early data");
    assert_eq!(&hi, b"hi");
    s.write_all(b"ping").await.expect("frame");
    let mut back = [0u8; 4];
    s.read_exact(&mut back).await.expect("echo");
    assert_eq!(&back, b"ping");

    let origin_head = seen.await.expect("origin");
    assert!(origin_head.contains("connection: upgrade"), "{origin_head}");
    assert!(origin_head.contains("upgrade: websocket"), "{origin_head}");
    drop(s);
    assert_eq!(settled(&stats).await.errors, 0);
    cancel.cancel();
}

// ─────────────── SOCKS5 失败路径 ───────────────

/// 以无认证方式连上，按域名请求目标，返回应答码。
async fn socks5_request_domain(proxy: SocketAddr, name: &[u8], port: u16) -> u8 {
    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(&[0x05, 0x01, 0x00]).await.expect("greet");
    let mut two = [0u8; 2];
    s.read_exact(&mut two).await.expect("method reply");
    let mut req = vec![0x05, 0x01, 0x00, 0x03, name.len() as u8];
    req.extend_from_slice(name);
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await.expect("socks request");
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).await.expect("socks reply");
    reply[1]
}

#[tokio::test]
async fn socks5_refused_target_is_counted_once() {
    let (proxy, stats, cancel) = start(base_rule(Mode::Forward)).await;
    assert_eq!(socks5_request_domain(proxy, b"127.0.0.1", 1).await, 0x05);
    assert_eq!(settled(&stats).await.errors, 1);
    cancel.cancel();
}

/// 域名里夹带换行，想往发给上游代理的 CONNECT 请求里塞首部。
#[tokio::test]
async fn socks5_domain_cannot_inject_headers_upstream() {
    let (upstream, recorded) = spawn_http_upstream(b"").await;
    let mut rule = base_rule(Mode::Forward);
    rule.upstream = http_upstream(upstream);
    let (proxy, _stats, cancel) = start(rule).await;

    let evil = b"a.com:443 HTTP/1.1\r\nX-Injected: yes\r\nX: b";
    assert_eq!(socks5_request_domain(proxy, evil, 443).await, 0x01);
    assert!(recorded.lock().is_empty(), "{:?}", recorded.lock());
    cancel.cancel();
}

/// 规则不要认证，客户端却配着用户名密码：照样放行，与 HTTP 那边一致。
#[tokio::test]
async fn socks5_credentials_are_ignored_when_not_required() {
    let echo = spawn_echo().await;
    let (proxy, _stats, cancel) = start(base_rule(Mode::Forward)).await;
    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(&[0x05, 0x01, 0x02]).await.expect("greet");
    let mut two = [0u8; 2];
    s.read_exact(&mut two).await.expect("method reply");
    assert_eq!(two, [0x05, 0x02]);
    s.write_all(&[0x01, 1, b'u', 1, b'p']).await.expect("auth");
    s.read_exact(&mut two).await.expect("auth reply");
    assert_eq!(two, [0x01, 0x00]);
    let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
    req.extend_from_slice(&echo.port().to_be_bytes());
    s.write_all(&req).await.expect("socks request");
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).await.expect("socks reply");
    assert_eq!(reply[1], 0x00);
    cancel.cancel();
}

/// 客户端地址的开头写错了（https、socks4，或把反向规则当 SOCKS 代理）：客户端只看到
/// 断线，原因要留在统计里供界面显示。
#[tokio::test]
async fn wrong_client_protocol_is_explained() {
    let mut reverse = base_rule(Mode::Reverse);
    reverse.target = Some("http://127.0.0.1:1".to_owned());
    for (rule, first) in [
        (base_rule(Mode::Forward), 0x16),
        (reverse.clone(), 0x16),
        (base_rule(Mode::Forward), 0x04),
        (reverse, 0x05),
    ] {
        let mode = rule.mode;
        let (proxy, stats, cancel) = start(rule).await;
        let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
        s.write_all(&[first, 0x01, 0x00]).await.expect("write");
        let _ = s.read(&mut [0u8; 1]).await;
        let snap = settled(&stats).await;
        assert_eq!(snap.errors, 1, "{mode:?} {first:#x}");
        assert!(snap.last_failure.is_some(), "{mode:?} {first:#x}");
        cancel.cancel();
    }
}

/// 认证失败只计认证失败，不再另计一次连接错误。
#[tokio::test]
async fn socks5_auth_failure_is_not_also_an_error() {
    let mut rule = base_rule(Mode::Forward);
    rule.auth = basic_auth("u", "p");
    let (proxy, stats, cancel) = start(rule).await;
    let mut s = TcpStream::connect(proxy).await.expect("connect proxy");
    s.write_all(&[0x05, 0x01, 0x02, 0x01, 1, b'u', 1, b'X']).await.expect("auth");
    let mut all = Vec::new();
    let _ = s.read_to_end(&mut all).await;
    drop(s);
    let snap = settled(&stats).await;
    assert_eq!((snap.auth_failures, snap.errors), (1, 0));
    cancel.cancel();
}

// ─────────────── 上游：SOCKS5 ───────────────

/// 一条 AOProxy 正向规则当另一条的 SOCKS5 上游，带用户名密码；目标域名由远端解析。
#[tokio::test]
async fn socks5_upstream_with_credentials() {
    let (origin, _) = spawn_origin().await;
    let mut far = base_rule(Mode::Forward);
    far.auth = basic_auth("u", "p");
    let (far_addr, far_stats, far_cancel) = start(far).await;

    let mut near = base_rule(Mode::Reverse);
    near.target = Some(format!("http://localhost:{}", origin.port()));
    near.upstream = Upstream {
        kind: UpstreamKind::Socks5,
        address: Some(far_addr.to_string()),
        username: Some("u".to_owned()),
        password: Some("p".to_owned()),
    };
    let (proxy, _stats, cancel) = start(near).await;
    let resp = round_trip(proxy, "GET / HTTP/1.1\r\nhost: p\r\nconnection: close\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert_eq!(far_stats.snapshot().total, 1);
    cancel.cancel();
    far_cancel.cancel();
}

// ─────────────── 改坏了也得有人发现 ───────────────

/// CONNECT 与普通请求走同一道认证。
#[tokio::test]
async fn forward_connect_requires_basic_auth() {
    let echo = spawn_echo().await;
    let mut rule = base_rule(Mode::Forward);
    rule.auth = basic_auth("alice", "s3cret");
    let (proxy, stats, cancel) = start(rule).await;

    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(format!("CONNECT {echo} HTTP/1.1\r\nhost: {echo}\r\n\r\n").as_bytes()).await.unwrap();
    let head = read_head(&mut s).await.unwrap();
    assert!(head.starts_with("HTTP/1.1 407"), "{head}");
    assert_eq!(stats.snapshot().auth_failures, 1);

    let cred = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(format!("CONNECT {echo} HTTP/1.1\r\nhost: {echo}\r\nproxy-authorization: Basic {cred}\r\n\r\n").as_bytes()).await.unwrap();
    assert!(read_head(&mut s).await.unwrap().starts_with("HTTP/1.1 200"));
    cancel.cancel();
}

/// 接一条连接，把对方最先发来的那些字节交出来，什么都不回。
async fn spawn_sniffer() -> (SocketAddr, tokio::sync::oneshot::Receiver<Vec<u8>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = s.read(&mut buf).await.unwrap_or(0);
        buf.truncate(n);
        let _ = tx.send(buf);
    });
    (addr, rx)
}

fn assert_client_hello(bytes: &[u8], server_name: &str) {
    assert_eq!(bytes.first(), Some(&0x16), "不是 TLS：{:?}", String::from_utf8_lossy(bytes));
    let name = server_name.as_bytes();
    assert!(bytes.windows(name.len()).any(|w| w == name), "SNI 不是 {server_name}");
}

/// https 目标、https:// 的代理请求、https 上游都必须走 TLS，且 SNI 是对方自己的名字：请求里有
/// API Key 与代理密码。看第一条记录就够了，用不着证书。
#[tokio::test]
async fn outbound_https_is_encrypted() {
    let (origin, sniffed) = spawn_sniffer().await;
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("https://localhost:{}", origin.port()));
    let (proxy, _, cancel) = start(rule).await;
    round_trip(proxy, "GET / HTTP/1.1\r\nhost: x\r\nx-api-key: k\r\nconnection: close\r\n\r\n").await;
    assert_client_hello(&sniffed.await.unwrap(), "localhost");
    cancel.cancel();

    let (origin, sniffed) = spawn_sniffer().await;
    let (proxy, _, cancel) = start(base_rule(Mode::Forward)).await;
    let port = origin.port();
    round_trip(proxy, &format!("GET https://localhost:{port}/ HTTP/1.1\r\nhost: localhost:{port}\r\nconnection: close\r\n\r\n")).await;
    assert_client_hello(&sniffed.await.unwrap(), "localhost");
    cancel.cancel();

    let (upstream, sniffed) = spawn_sniffer().await;
    let mut rule = base_rule(Mode::Forward);
    rule.upstream = Upstream {
        kind: UpstreamKind::Https,
        address: Some(format!("localhost:{}", upstream.port())),
        username: Some("u".to_owned()),
        password: Some("p".to_owned()),
    };
    let (proxy, _, cancel) = start(rule).await;
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nhost: example.com:443\r\n\r\n").await.unwrap();
    assert_client_hello(&sniffed.await.unwrap(), "localhost");
    cancel.cancel();
}

#[tokio::test]
async fn http_upstream_receives_the_configured_credentials() {
    let (upstream, recorded) = spawn_http_upstream(b"").await;
    let mut rule = base_rule(Mode::Forward);
    rule.upstream = Upstream {
        username: Some("u".to_owned()),
        password: Some("p".to_owned()),
        ..http_upstream(upstream)
    };
    let (proxy, _, cancel) = start(rule).await;
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nhost: example.com:443\r\n\r\n").await.unwrap();
    assert!(read_head(&mut s).await.unwrap().starts_with("HTTP/1.1 200"));
    assert!(first_head(&recorded).contains("proxy-authorization: basic dtpw"), "{}", first_head(&recorded));
    cancel.cancel();
}

/// 上游拒绝、目标连不上，都不能告诉客户端隧道已通。
#[tokio::test]
async fn failed_connect_is_not_answered_with_200() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        read_head(&mut s).await;
        s.write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let mut refused = base_rule(Mode::Forward);
    refused.upstream = http_upstream(upstream);
    let dead = { TcpListener::bind(("127.0.0.1", 0)).await.unwrap().local_addr().unwrap() };
    for (rule, target) in [(refused, "example.com:443".to_owned()), (base_rule(Mode::Forward), dead.to_string())] {
        let (proxy, stats, cancel) = start(rule).await;
        let mut s = TcpStream::connect(proxy).await.unwrap();
        s.write_all(format!("CONNECT {target} HTTP/1.1\r\nhost: {target}\r\n\r\n").as_bytes()).await.unwrap();
        let head = read_head(&mut s).await.unwrap();
        assert!(head.starts_with("HTTP/1.1 502"), "{head}");
        assert_eq!(stats.snapshot().errors, 1);
        cancel.cancel();
    }
}

/// 状态码、正文与端到端首部原样送回，逐跳首部不送。查询串不进日志：有的 API 把密钥放在里面。
///
/// 本测试程序里只有这一个用例初始化日志，它每个进程只能初始化一次。
#[tokio::test]
async fn response_is_relayed_and_query_is_not_logged() {
    use aoproxy_core::log::{init, LogBuffer};
    let (buffer, _rx) = LogBuffer::new();
    init(true, aoproxy_core::config::LogLevel::Trace, Some(buffer.clone()));

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let origin = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        read_head(&mut s).await;
        s.write_all(b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 7\r\nconnection: close, x-hop\r\nx-hop: 1\r\nkeep-alive: timeout=5\r\ncontent-length: 4\r\n\r\nslow").await.unwrap();
    });
    let mut rule = base_rule(Mode::Reverse);
    rule.target = Some(format!("http://{origin}"));
    let (proxy, _, cancel) = start(rule).await;
    let resp = round_trip(proxy, "GET /v1/models?key=TOPSECRET HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 429") && resp.ends_with("slow"), "{resp}");
    assert!(resp.contains("retry-after: 7"), "{resp}");
    assert!(!resp.contains("x-hop") && !resp.contains("keep-alive"), "{resp}");
    let log: Vec<String> = buffer.snapshot().into_iter().map(|e| e.message).collect();
    assert!(log.iter().any(|m| m.contains("/v1/models")), "{log:?}");
    assert!(!log.iter().any(|m| m.contains("TOPSECRET")), "{log:?}");
    cancel.cancel();
}

/// 连续保存、旁边有坏规则时保存、保存设置、删除正在运行的规则。
#[tokio::test]
async fn engine_saves_repeatedly_and_deleting_frees_the_port() {
    use aoproxy_core::config::{AppConfig, ConfigFile};
    use aoproxy_core::{Config, Engine};
    let port = |l: &std::net::TcpListener| l.local_addr().unwrap().port();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = format!("127.0.0.1:{}", port(&probe));
    drop(probe);
    let path = std::env::temp_dir().join(format!("aoproxy_gap_{}.toml", std::process::id()));
    let mut config = Config::default_empty();
    let mut broken = base_rule(Mode::Reverse); // 没有目标
    broken.id = "broken".to_owned();
    broken.enabled = false;
    config.rules.push(broken);
    config.save(&path).unwrap();

    let engine = Engine::from_file(ConfigFile::load(&path).unwrap());
    let mut rule = base_rule(Mode::Forward);
    rule.listen = listen.clone();
    for name in ["one", "two", "three"] {
        rule.name = name.to_owned();
        assert!(engine.upsert_rule(rule.clone()).await.expect("每次都存得下").is_none());
        assert_eq!(Config::load(&path).unwrap().rule("e2e").unwrap().name, name);
    }
    engine.set_app_config(AppConfig { minimize_to_tray: false, logging_enabled: true, ..AppConfig::default() });
    engine.save_app_config().unwrap();
    assert!(!Config::load(&path).unwrap().app.minimize_to_tray);

    assert!(std::net::TcpListener::bind(&listen).is_err(), "规则正在运行");
    engine.remove_rule("e2e").await.unwrap();
    std::net::TcpListener::bind(&listen).expect("删除规则后端口应已释放");
    let _ = std::fs::remove_file(&path);
}
