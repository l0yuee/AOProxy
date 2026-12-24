//! 反向模式的目标地址 `http(s)://主机[:端口][/基路径]`。
//!
//! 校验与转发用同一个解析器。两边各写一份的话，结论迟早不一致：`config check` 说合法，
//! 跑起来却拿 `[::1]`、`host:99999` 当主机名去拨号，每个请求都是 502。

use http::uri::{Authority, PathAndQuery};

/// 拆开的目标地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub use_tls: bool,
    /// 主机名或 IP；IPv6 不带方括号。
    pub host: String,
    pub port: u16,
    /// 目标 URL 自带的基路径，已去掉末尾斜杠；无基路径时为空串。
    pub base_path: String,
}

impl Target {
    /// 解析目标地址。出错时返回说明原因的 i18n 词条键。
    ///
    /// 用户名密码、查询串与片段一律不收：它们不会被转发，而整个地址会出现在日志与
    /// 界面上，写在里面的密码就跟着泄露了。
    pub fn parse(url: &str) -> Result<Self, &'static str> {
        let (scheme, rest) = url.split_once("://").ok_or("valid.target_scheme")?;
        let use_tls = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => return Err("valid.target_scheme"),
        };

        let (authority, path) = match rest.find('/') {
            Some(idx) => rest.split_at(idx),
            None => (rest, ""),
        };
        if authority.is_empty() || authority.starts_with(':') {
            return Err("valid.target_host");
        }
        const INVALID: &str = "valid.target_invalid";
        if authority.contains('@') || url.contains(['?', '#']) {
            return Err(INVALID);
        }
        // 非法字符（空白、控制符、非 ASCII）交给 http 库的语法检查。
        authority.parse::<Authority>().map_err(|_| INVALID)?;
        if !path.is_empty() {
            path.parse::<PathAndQuery>().map_err(|_| INVALID)?;
        }

        // 结尾不是「:端口」的，补上默认端口再走同一个解析函数。
        let default_port = if use_tls { 443 } else { 80 };
        let has_port = !authority.ends_with(']') && authority.contains(':');
        let owned;
        let full = if has_port {
            authority
        } else {
            owned = format!("{authority}:{default_port}");
            &owned
        };
        let (host, port) = super::parse_host_port(full).map_err(|()| INVALID)?;
        // `https//host` 漏了冒号，补上协议后成了 `https://https//host`。
        if ["http", "https"].iter().any(|s| host.eq_ignore_ascii_case(s)) {
            return Err("valid.target_scheme");
        }

        Ok(Self {
            use_tls,
            host: host.to_owned(),
            port,
            base_path: path.trim_end_matches('/').to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(url: &str) -> (bool, String, u16, String) {
        let t = Target::parse(url).unwrap_or_else(|e| panic!("{url}: {e}"));
        (t.use_tls, t.host, t.port, t.base_path)
    }

    #[test]
    fn accepts_usable_targets() {
        for (url, tls, host, port, base) in [
            ("https://api.anthropic.com", true, "api.anthropic.com", 443, ""),
            ("HTTPS://api.anthropic.com/", true, "api.anthropic.com", 443, ""),
            ("http://10.0.0.5:8000/api/", false, "10.0.0.5", 8000, "/api"),
            ("http://[::1]", false, "::1", 80, ""),
            ("https://[::1]:8443/v1", true, "::1", 8443, "/v1"),
        ] {
            assert_eq!(parts(url), (tls, host.to_owned(), port, base.to_owned()), "{url}");
        }
    }

    #[test]
    fn rejects_targets_that_cannot_work() {
        for url in [
            "api.anthropic.com",
            "ftp://host",
            "https://",
            "https://:443",
            "https://h:",
            "https://h:abc",
            "https://h:99999",
            "https://h:0",
            "https://h?x=1",
            "https://h/p?x=1",
            "https://h#f",
            "https://a b",
            "https://http://h",
            "https://https//api.anthropic.com",
            "https://[",
            "https://::1",
            "https://user:secret@h",
        ] {
            assert!(Target::parse(url).is_err(), "{url} 不该通过");
        }
    }
}
