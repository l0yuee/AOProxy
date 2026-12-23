//! 客户端该怎么接入一条规则：给出要设的环境变量与取值。
//!
//! 规则建好之后，用户的下一个问题总是「那我的客户端填什么」。CLI 启动时与 GUI 的
//! 「复制接入设置」都从这里取答案。

use super::{parse_listen, AuthKind, Mode, Rule};

/// 接入一条规则所需的设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSetting {
    /// 环境变量名；认不出目标是哪家服务时为 `None`，此时 `value` 是要填的 Base URL。
    pub variable: Option<&'static str>,
    pub value: String,
}

impl Rule {
    /// 客户端接入这条规则的设置。监听地址不合法时返回 `None`。
    ///
    /// `with_secrets` 为假时凭据换成 `***`，用于日志。监听 `0.0.0.0` 的给出 127.0.0.1，
    /// 即本机上的客户端该用的地址。
    ///
    /// 反向模式的 Basic 认证要靠客户端另发首部，网址里表达不了，这里不含它。
    pub fn client_setting(&self, with_secrets: bool) -> Option<ClientSetting> {
        let mut addr = parse_listen(&self.listen).ok()?;
        if addr.ip().is_unspecified() {
            addr.set_ip(if addr.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            });
        }
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        let secret = |s: &str| {
            if with_secrets {
                encode_userinfo(s)
            } else {
                "***".to_owned()
            }
        };

        if self.mode == Mode::Forward {
            let credentials = match (self.auth.kind, &self.auth.username, &self.auth.password) {
                (AuthKind::Basic, Some(u), Some(p)) => format!("{}:{}@", secret(u), secret(p)),
                _ => String::new(),
            };
            return Some(ClientSetting {
                variable: Some("HTTPS_PROXY"),
                value: format!("{scheme}://{credentials}{addr}"),
            });
        }

        let mut value = format!("{scheme}://{addr}");
        if let (AuthKind::Token, Some(token)) = (self.auth.kind, &self.auth.token) {
            value.push('/');
            // 令牌的字符集校验过，能直接写进路径。
            value.push_str(if with_secrets { token } else { "***" });
        }
        let target = self.target.as_deref().and_then(|t| super::Target::parse(t).ok());
        let host = target.as_ref().map_or("", |t| t.host.as_str());
        let variable = if host.contains("anthropic") {
            Some("ANTHROPIC_BASE_URL")
        } else if host.contains("openai") {
            // OpenAI 的 Base URL 按惯例含 `/v1`；目标自带路径时以它为准，不再添。
            if target.is_some_and(|t| t.base_path.is_empty()) {
                value.push_str("/v1");
            }
            Some("OPENAI_BASE_URL")
        } else {
            None
        };
        Some(ClientSetting { variable, value })
    }
}

/// 百分号编码，使任意字符都能放进网址的用户名密码部分。
fn encode_userinfo(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || b"-._~".contains(&b) => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{AuthConfig, TlsConfig, Upstream};
    use super::*;

    fn rule(mode: Mode, target: Option<&str>, listen: &str) -> Rule {
        Rule {
            id: "a".into(),
            name: String::new(),
            enabled: true,
            mode,
            listen: listen.into(),
            target: target.map(str::to_owned),
            upstream: Upstream::default(),
            tls: None,
            auth: AuthConfig::default(),
        }
    }

    fn text(rule: &Rule, with_secrets: bool) -> String {
        let s = rule.client_setting(with_secrets).unwrap();
        format!("{}={}", s.variable.unwrap_or("-"), s.value)
    }

    #[test]
    fn reverse_rules_give_a_base_url() {
        let r = |t| rule(Mode::Reverse, Some(t), "0.0.0.0:8080");
        assert_eq!(text(&r("https://api.anthropic.com"), true), "ANTHROPIC_BASE_URL=http://127.0.0.1:8080");
        assert_eq!(text(&r("https://api.openai.com"), true), "OPENAI_BASE_URL=http://127.0.0.1:8080/v1");
        assert_eq!(text(&r("https://api.openai.com/v1"), true), "OPENAI_BASE_URL=http://127.0.0.1:8080");
        assert_eq!(text(&r("https://example.com"), true), "-=http://127.0.0.1:8080");
    }

    #[test]
    fn secrets_are_encoded_or_masked() {
        let mut r = rule(Mode::Forward, None, "127.0.0.1:8443");
        r.tls = Some(TlsConfig { cert: "c".into(), key: "k".into() });
        r.auth = AuthConfig {
            kind: AuthKind::Basic,
            username: Some("al".into()),
            password: Some("p@s:s".into()),
            token: None,
        };
        assert_eq!(text(&r, true), "HTTPS_PROXY=https://al:p%40s%3As@127.0.0.1:8443");
        assert_eq!(text(&r, false), "HTTPS_PROXY=https://***:***@127.0.0.1:8443");

        let mut r = rule(Mode::Reverse, Some("https://api.anthropic.com"), "[::]:1");
        r.auth.kind = AuthKind::Token;
        r.auth.token = Some("tok".into());
        assert_eq!(text(&r, true), "ANTHROPIC_BASE_URL=http://[::1]:1/tok");
        assert_eq!(text(&r, false), "ANTHROPIC_BASE_URL=http://[::1]:1/***");
    }
}
