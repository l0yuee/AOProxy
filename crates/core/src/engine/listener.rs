//! 监听器：绑定端口，接受连接，分发到正向或反向代理处理器。
//!
//! 绑定与服务分成两步：[`bind`] 可失败，调用方等它返回就能当场拿到"端口被占用"
//! 这类错误；[`serve`] 才进入长跑的 accept 循环。若把两者合在一个 spawn 里，
//! 绑定失败就只能事后从日志里找。
//!
//! 每条连接都先包一层 [`CountingStream`]，TLS 握手（如有）在计数层之上完成，
//! 因此统计到的是线路上的字节数。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::config::{parse_listen, Mode, Rule};
use crate::engine::counter::CountingStream;
use crate::engine::forward::PeekStream;
use crate::engine::http_relay::{BoxError, Session};
use crate::engine::tls::build_acceptor;
use crate::error::{Error, Result};
use crate::status::Stats;

/// 新连接完成握手的时限：TLS 握手、送来第一个字节、SOCKS5 协商、HTTP 请求头各自不得超过它。
///
/// 连上之后一声不吭的连接会一直占着一个文件描述符。公网端口上被人攒够一千来个，
/// 进程的描述符就用完了，正常客户端再也连不进来。60 秒与 nginx 的
/// `client_header_timeout`、`ssl_handshake_timeout` 默认值一致，正常客户端碰不到。
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

/// accept 因资源不足（描述符用尽、内存不足）失败后，歇多久再试。
/// 立刻重试只会在同一个错误上空转，把 CPU 和日志一起烧掉。
const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

/// 已绑定好的监听资源，交给 [`serve`] 运行。
pub struct Bound {
    listener: TcpListener,
    tls: Option<tokio_rustls::TlsAcceptor>,
}

impl Bound {
    /// 实际绑定到的地址。`listen` 写 `127.0.0.1:0` 时端口由内核分配，
    /// 只有绑定之后才知道它是几号——集成测试靠这个拿到端口再去连。
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// 绑定端口并准备 TLS acceptor。地址非法、端口被占用或证书读取失败都在这里暴露。
pub async fn bind(rule: &Rule) -> Result<Bound> {
    // 引擎持有的配置未必校验过：界面允许带着一条坏规则启动，好让用户去修它。
    // 坏规则走到这里必须停下，认证字段不全之类的问题不能带到线上。
    rule.validate()?;
    let addr = parse_listen(&rule.listen)
        .map_err(|_| Error::rule(rule.label(), crate::i18n::tr("valid.listen_invalid")))?;

    // 证书先于端口校验：拿不到证书就没必要占端口。
    let tls = rule.tls.as_ref().map(build_acceptor).transpose()?;

    let listener = TcpListener::bind(addr).await.map_err(|e| Error::Bind {
        id: rule.label(),
        addr,
        source: e,
    })?;

    Ok(Bound { listener, tls })
}

/// 运行 accept 循环直到 `cancel` 被触发。
///
/// 取消后不再接受新连接，已有连接上也不再接受新请求；正在传输的响应（SSE）传完为止。
/// 已建立的隧道不受 `cancel` 影响，由 `cut` 切断。
///
/// accept 出错不会结束循环，见 [`is_connection_error`]。
pub async fn serve(
    bound: Bound,
    rule: Rule,
    stats: Arc<Stats>,
    cancel: CancellationToken,
    cut: CancellationToken,
) {
    let Bound { listener, tls } = bound;

    let rule = Arc::new(rule);

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let session = Session::new(
                            Arc::clone(&rule),
                            Arc::clone(&stats),
                            peer_addr,
                            cancel.clone(),
                            cut.clone(),
                        );
                        tokio::spawn(handle_conn(stream, session, tls.clone()));
                    }
                    // accept 出错不能结束循环：那样规则就永久停摆了，而进程还活着，
                    // systemd 也不会来重启它。连接在 accept 之前就被对端重置属于常态，
                    // 直接接着 accept；其余多半是描述符用尽（EMFILE / ENFILE）这类
                    // 资源不足，等占着的连接释放后自会恢复，歇一会儿再试。
                    Err(e) if is_connection_error(&e) => {
                        tracing::debug!(rule_id = %rule.id, "accept error: {e}");
                    }
                    Err(e) => {
                        tracing::warn!(rule_id = %rule.id, "accept error, retrying in 1s: {e}");
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(ACCEPT_BACKOFF) => {}
                        }
                    }
                }
            }
        }
    }

    tracing::info!(rule_id = %rule.id, "{}", crate::i18n::tr("log.rule_stopped"));
}

/// 连接结束时（包括处理中途 panic）把活跃数减回去。
struct ActiveConn(Arc<Stats>);

impl ActiveConn {
    fn open(stats: &Arc<Stats>) -> Self {
        stats.conn_open();
        Self(Arc::clone(stats))
    }
}

impl Drop for ActiveConn {
    fn drop(&mut self) {
        self.0.conn_close();
    }
}

async fn handle_conn(
    stream: TcpStream,
    session: Session,
    tls: Option<tokio_rustls::TlsAcceptor>,
) {
    super::tune_socket(&stream);
    let _active = ActiveConn::open(&session.stats);
    let stream = CountingStream::new(stream, session.stats.byte_counters());

    let result = match tls {
        Some(acceptor) => {
            let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream));
            match session.cancel.run_until_cancelled(handshake).await {
                None => return, // 规则停了，握手不必做完
                Some(Ok(Ok(tls_stream))) => dispatch(tls_stream, &session, true).await,
                Some(Ok(Err(e))) if is_not_tls(&e) => {
                    misdirected(&session, "log.client_not_tls");
                    return;
                }
                // 端口扫描、证书不被客户端接受都会走到这里，记 debug 即可。
                Some(Ok(Err(e))) => Err(format!("TLS handshake failed: {e}").into()),
                Some(Err(_)) => Err("TLS handshake timed out".into()),
            }
        }
        None => dispatch(stream, &session, false).await,
    };

    if let Err(e) = result {
        tracing::debug!(rule_id = %session.rule.id, "connection error from {}: {e}", session.peer_addr);
        session.stats.error();
    }
}

/// 按规则模式分发。明文流与 TLS 解密后的流走的是同一个函数。
///
/// 分发前先等客户端送来第一个字节（最多 [`HANDSHAKE_TIMEOUT`]），再用 [`PeekStream`]
/// 还回去：正向模式要靠它判断协议，反向模式则顺带挡掉连上后一声不吭的连接。
async fn dispatch<S>(
    mut stream: S,
    session: &Session,
    over_tls: bool,
) -> std::result::Result<(), BoxError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut first = [0u8; 1];
    let reading = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read(&mut first));
    let Some(read) = session.cancel.run_until_cancelled(reading).await else {
        return Ok(()); // 规则停了，这条连接还什么都没说：直接关掉
    };
    if read.map_err(|_| "client sent nothing before the handshake timeout")?? == 0 {
        return Ok(()); // 客户端连上就关，正常收尾
    }

    let mode = session.rule.mode;
    let hint = match first[0] {
        0x16 if !over_tls => Some("log.client_tls"),
        0x04 if mode == Mode::Forward => Some("log.client_socks4"),
        0x04 | 0x05 if mode == Mode::Reverse => Some("log.client_socks_to_reverse"),
        _ => None,
    };
    if let Some(key) = hint {
        misdirected(session, key);
        return Ok(());
    }

    let stream = PeekStream::with_byte(stream, first[0]);
    match mode {
        Mode::Forward => crate::engine::forward::handle_forward(stream, session).await,
        Mode::Reverse => crate::engine::reverse::handle_reverse(stream, session).await,
    }
}

/// 客户端说的协议与规则对不上，几乎总是地址的开头写错了（`https://` 与 `http://`、
/// `socks4://` 与 `socks5://`）。客户端那边只会看到连接断开，日志里得把话说明白。
fn misdirected(session: &Session, key: &str) {
    session.fail(crate::i18n::tr_args(key, &[("peer", &session.peer_addr.to_string())]));
}

/// 对着 TLS 端口说明文：rustls 认不出第一条记录。
fn is_not_tls(e: &std::io::Error) -> bool {
    e.get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .is_some_and(|e| {
            matches!(e, rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType))
        })
}

/// 连接在 accept 之前就已被对端放弃或重置：换下一个连接接着 accept 即可，不必退避。
fn is_connection_error(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        e.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
    )
}
