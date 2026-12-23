//! 反向代理处理器。
//!
//! 接受入站请求，全部转发到 `rule.target`，并处理：
//!
//! - 路径令牌认证（剥掉令牌再转发）
//! - Basic 认证（走 `Proxy-Authorization`，见下）
//! - `Host` 重写与目标基路径拼接
//! - Hop-by-hop 头剥离（RFC 9110 §7.6.1）
//! - `https://` 目标的 TLS 握手
//! - 请求体与响应体全程流式，SSE 逐块送达，不做整体缓冲
//! - `Authorization` / `x-api-key` / `anthropic-*` / `openai-*` 原样透传
//!
//! 为什么 Basic 认证读 `Proxy-Authorization` 而不是 `Authorization`：后者装的是
//! 客户端发给 AI 服务的 API key，必须原样透传。若本代理去消费它，密钥就到不了
//! 目标服务；回 401 又会诱导客户端把凭据塞进同一个头。因此代理自己的凭据单独走
//! `Proxy-Authorization`，失败回 407，该头随即被当作 hop-by-hop 剥掉。

use std::net::SocketAddr;
use std::sync::Arc;

use http::{Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::config::{Rule, Target};
use crate::engine::auth;
use crate::engine::http_relay::{
    self, drain_body, text_response, BoxError, Destination, ProxyBody, TunnelSlot,
    DRAIN_LIMIT_UNAUTHENTICATED,
};
use crate::status::Stats;

// ─────────────── 公开入口 ───────────────

/// 处理一条反向代理连接。`stream` 已是明文（TLS 入站在上层解密）。
pub async fn handle_reverse<S>(
    stream: S,
    peer_addr: SocketAddr,
    rule: &Arc<Rule>,
    stats: &Arc<Stats>,
    cancel: &CancellationToken,
) -> Result<(), BoxError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    http_relay::serve_connection(stream, rule, stats, cancel, |req, slot| {
        serve_reverse(req, peer_addr, Arc::clone(rule), Arc::clone(stats), slot)
    })
    .await
}

// ─────────────── 核心处理 ───────────────

async fn serve_reverse(
    req: Request<Incoming>,
    peer_addr: SocketAddr,
    rule: Arc<Rule>,
    stats: Arc<Stats>,
    slot: TunnelSlot,
) -> Response<ProxyBody> {
    // ── Basic 认证（未配置时 check_basic 直接放行）──
    let credential = req
        .headers()
        .get(http::header::PROXY_AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if !auth::check_basic(&rule.auth, credential).is_ok() {
        auth::record_failure(&rule, &stats, peer_addr);
        drain_body(req.into_body(), DRAIN_LIMIT_UNAUTHENTICATED).await;
        return http_relay::proxy_auth_required();
    }

    // ── 路径令牌认证（未配置时原样返回）──
    let original_path = req
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |p| p.as_str().to_owned());

    let Ok(stripped_path) = auth::check_path_token(&rule.auth, &original_path) else {
        auth::record_failure(&rule, &stats, peer_addr);
        drain_body(req.into_body(), DRAIN_LIMIT_UNAUTHENTICATED).await;
        // 回 404 而不是 401：令牌错误与路径不存在对外表现一致，不给探测者信号。
        return text_response(StatusCode::NOT_FOUND, "Not Found");
    };

    // 把反向规则的端口填进了 HTTPS_PROXY。照转给目标只会换来一个看不懂的断连，
    // 不如直说；放在认证之后，不给探测者多余的信息。
    if req.method() == Method::CONNECT {
        return text_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "AOProxy: this port is a reverse rule. Use it as the API base URL, not as a proxy\n",
        );
    }

    // ── 解析目标 ──
    let Some(target) = rule.target.as_deref().and_then(|t| Target::parse(t).ok()) else {
        // 启动时校验过，走不到这里。
        stats.error();
        return text_response(StatusCode::BAD_GATEWAY, "Bad Gateway");
    };

    let path = join_path(&target.base_path, &stripped_path);
    let dest = Destination {
        use_tls: target.use_tls,
        host: &target.host,
        port: target.port,
        path: &path,
    };
    http_relay::forward(req, dest, &rule, &stats, &slot).await
}

/// 把目标基路径接在请求路径前面。`base` 要么为空，要么以 `/` 开头且不以 `/` 结尾。
fn join_path(base: &str, rest: &str) -> String {
    if base.is_empty() {
        rest.to_owned()
    } else if rest == "/" {
        base.to_owned()
    } else if let Some(query) = rest.strip_prefix("/?") {
        format!("{base}?{query}")
    } else {
        format!("{base}{rest}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_base_path() {
        assert_eq!(join_path("", "/v1/messages"), "/v1/messages");
        assert_eq!(join_path("/api", "/v1/messages"), "/api/v1/messages");
        assert_eq!(join_path("/api", "/"), "/api");
        assert_eq!(join_path("/api", "/?a=1"), "/api?a=1");
        // 查询串跟着路径一起过去
        assert_eq!(join_path("/api", "/v1?stream=true"), "/api/v1?stream=true");
    }
}
