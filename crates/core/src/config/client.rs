//! 客户端该怎么接入一条规则。
//!
//! 规则建好之后，用户的下一个问题总是「那我的客户端填什么」。CLI 启动时与 GUI 的
//! 「复制接入设置」都从这里取答案。

use base64::Engine as _;

use super::{is_path_segment_byte, parse_listen, AuthKind, Mode, Rule};
use crate::i18n::{tr, tr_args};
use crate::percent;

/// 接入一条规则所需的设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSetting {
    pub kind: ClientKind,
    /// 代理地址（正向）或 Base URL（反向）。
    pub url: String,
    /// 反向模式的 Basic 认证要另发的 `Proxy-Authorization` 首部值，网址里表达不了。
    pub proxy_authorization: Option<String>,
    /// 照抄之外还要留意的事，已按当前语言给出。
    pub notes: Vec<&'static str>,
}

/// 设置要填到哪里。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    /// 正向代理：环境变量 `HTTPS_PROXY`。
    Proxy,
    /// Claude Code 等：环境变量 `ANTHROPIC_BASE_URL`。
    Anthropic,
    /// Codex：配置文件里的 `openai_base_url`。它不认 `OPENAI_BASE_URL`（0.164 实测），
    /// 给环境变量的话 Codex 会绕过本代理直连。用 OpenAI SDK 的程序才认那个变量。
    OpenAi,
    /// 认不出目标是哪家服务，只能给出 Base URL。
    Other,
}

/// 粘贴设置的终端，决定怎么赋值、怎么加引号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Posix,
    PowerShell,
}

impl Shell {
    /// 本平台的默认终端。
    pub fn native() -> Self {
        if cfg!(windows) {
            Self::PowerShell
        } else {
            Self::Posix
        }
    }

    /// 一条设环境变量的命令。两边都用单引号：双引号里的 `$` 会被展开，
    /// 令牌里若有它，客户端拿到的就是另一个令牌了。
    fn set_variable(self, name: &str, value: &str) -> String {
        match self {
            Self::Posix => format!("export {name}='{}'", value.replace('\'', r"'\''")),
            Self::PowerShell => format!("$env:{name} = '{}'", value.replace('\'', "''")),
        }
    }
}

impl ClientSetting {
    /// 要设的环境变量，按顺序。Codex 与认不出的目标不靠环境变量。
    fn variables(&self) -> Vec<(&'static str, String)> {
        let name = match self.kind {
            ClientKind::Proxy => "HTTPS_PROXY",
            ClientKind::Anthropic => "ANTHROPIC_BASE_URL",
            ClientKind::OpenAi | ClientKind::Other => return Vec::new(),
        };
        let mut vars = vec![(name, self.url.clone())];
        if let (ClientKind::Anthropic, Some(value)) = (self.kind, &self.proxy_authorization) {
            vars.push(("ANTHROPIC_CUSTOM_HEADERS", format!("Proxy-Authorization: {value}")));
        }
        vars
    }

    /// 供复制的文本：能直接粘贴到终端、Codex 配置文件或客户端设置里。
    pub fn paste_text(&self, shell: Shell) -> String {
        match self.kind {
            ClientKind::OpenAi => format!("openai_base_url = \"{}\"", self.url),
            ClientKind::Other => self.url.clone(),
            ClientKind::Proxy | ClientKind::Anthropic => self
                .variables()
                .iter()
                .map(|(name, value)| shell.set_variable(name, value))
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// 复制之后告诉用户该粘贴到哪里，附上各条注意事项。不含设置的内容：里面可能有密码。
    pub fn paste_hint(&self, shell: Shell) -> String {
        let hint = match self.kind {
            ClientKind::OpenAi => tr("setup.codex").to_owned(),
            ClientKind::Other => tr("setup.base_url").to_owned(),
            ClientKind::Proxy | ClientKind::Anthropic => {
                let names: Vec<_> = self.variables().iter().map(|(name, _)| *name).collect();
                let key = match shell {
                    Shell::Posix => "setup.env",
                    Shell::PowerShell => "setup.env_powershell",
                };
                tr_args(key, &[("what", &names.join(", "))])
            }
        };
        std::iter::once(hint.as_str())
            .chain(self.notes.iter().copied())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 一行写完的说明，给日志用。
    pub fn summary(&self) -> String {
        let mut text = match self.kind {
            ClientKind::OpenAi => tr_args("setup.codex_line", &[("url", &self.url)]),
            ClientKind::Other => format!("Base URL {}", self.url),
            ClientKind::Proxy | ClientKind::Anthropic => self
                .variables()
                .iter()
                .map(|(name, value)| {
                    if value.contains(' ') {
                        format!("{name}='{value}'")
                    } else {
                        format!("{name}={value}")
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        };
        for note in &self.notes {
            text.push_str(" · ");
            text.push_str(note);
        }
        text
    }
}

impl Rule {
    /// 客户端接入这条规则的设置。监听地址不合法、或端口由系统分配（写的是 0）时
    /// 返回 `None`。
    ///
    /// `with_secrets` 为假时凭据换成 `***`，用于日志。监听 `0.0.0.0` 的给出 127.0.0.1，
    /// 即本机上的客户端该用的地址，并附一句说明。
    pub fn client_setting(&self, with_secrets: bool) -> Option<ClientSetting> {
        let mut addr = parse_listen(&self.listen).ok()?;
        if addr.port() == 0 {
            return None;
        }
        let mut notes = Vec::new();
        if addr.ip().is_unspecified() {
            addr.set_ip(if addr.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            });
            notes.push(tr("setup.note_lan"));
        }
        let scheme = if self.tls.is_some() {
            // 证书签给域名，几乎不会签给 127.0.0.1，照抄地址客户端会拒绝连接。
            notes.push(tr("setup.note_tls"));
            "https"
        } else {
            "http"
        };
        let mask = |s: String| if with_secrets { s } else { "***".to_owned() };
        let basic = match (self.auth.kind, &self.auth.username, &self.auth.password) {
            (AuthKind::Basic, Some(u), Some(p)) => Some((u.as_str(), p.as_str())),
            _ => None,
        };

        if self.mode == Mode::Forward {
            let secret = |s: &str| mask(percent::encode(s, b"-._~"));
            let credentials = basic
                .map(|(u, p)| format!("{}:{}@", secret(u), secret(p)))
                .unwrap_or_default();
            return Some(ClientSetting {
                kind: ClientKind::Proxy,
                url: format!("{scheme}://{credentials}{addr}"),
                proxy_authorization: None,
                notes,
            });
        }

        let mut url = format!("{scheme}://{addr}");
        if let (AuthKind::Token, Some(token)) = (self.auth.kind, &self.auth.token) {
            url.push('/');
            url.push_str(&mask(encode_token(token)));
        }
        let target = self.target.as_deref().and_then(|t| super::Target::parse(t).ok());
        let host = target.as_ref().map_or("", |t| t.host.as_str());
        let kind = if host.contains("anthropic") {
            ClientKind::Anthropic
        } else if host.contains("openai") {
            // OpenAI 的 Base URL 按惯例含 `/v1`；目标自带路径时以它为准，不再添。
            if target.is_some_and(|t| t.base_path.is_empty()) {
                url.push_str("/v1");
            }
            ClientKind::OpenAi
        } else {
            ClientKind::Other
        };
        let proxy_authorization = basic.map(|(u, p)| {
            let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
            format!("Basic {}", mask(encoded))
        });
        if proxy_authorization.is_some() && kind != ClientKind::Anthropic {
            notes.push(tr("setup.note_header"));
        }
        Some(ClientSetting { kind, url, proxy_authorization, notes })
    }
}

/// 令牌写进网址时的样子：路径段里能直接写的原样写（含 `%`），其余编码。
fn encode_token(token: &str) -> String {
    token
        .chars()
        .map(|c| match u8::try_from(c) {
            Ok(b) if is_path_segment_byte(b) => c.to_string(),
            _ => percent::encode(c.encode_utf8(&mut [0; 4]), b""),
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

    fn basic(user: &str, password: &str) -> AuthConfig {
        AuthConfig {
            kind: AuthKind::Basic,
            username: Some(user.into()),
            password: Some(password.into()),
            token: None,
        }
    }

    fn posix(rule: &Rule) -> String {
        rule.client_setting(true).unwrap().paste_text(Shell::Posix)
    }

    #[test]
    fn reverse_rules_give_a_base_url() {
        let r = |t| rule(Mode::Reverse, Some(t), "127.0.0.1:8080");
        assert_eq!(posix(&r("https://api.anthropic.com")), "export ANTHROPIC_BASE_URL='http://127.0.0.1:8080'");
        assert_eq!(posix(&r("https://example.com")), "http://127.0.0.1:8080");
    }

    /// Codex 不读 `OPENAI_BASE_URL`，给它环境变量等于让它绕过代理直连。
    #[test]
    fn openai_rules_give_the_codex_config_key() {
        let r = |t| rule(Mode::Reverse, Some(t), "127.0.0.1:8081");
        assert_eq!(posix(&r("https://api.openai.com")), "openai_base_url = \"http://127.0.0.1:8081/v1\"");
        assert_eq!(posix(&r("https://api.openai.com/v1")), "openai_base_url = \"http://127.0.0.1:8081\"");
        let setting = r("https://api.openai.com").client_setting(true).unwrap();
        for text in [setting.paste_hint(Shell::Posix), setting.summary()] {
            assert!(text.contains("config.toml") && text.contains("OPENAI_BASE_URL"), "{text}");
        }
    }

    #[test]
    fn secrets_are_encoded_or_masked() {
        let mut r = rule(Mode::Forward, None, "127.0.0.1:8443");
        r.auth = basic("al", "p@s:s");
        assert_eq!(posix(&r), "export HTTPS_PROXY='http://al:p%40s%3As@127.0.0.1:8443'");
        assert_eq!(r.client_setting(false).unwrap().summary(), "HTTPS_PROXY=http://***:***@127.0.0.1:8443");

        let mut r = rule(Mode::Reverse, Some("https://api.anthropic.com"), "[::1]:1");
        r.auth.kind = AuthKind::Token;
        r.auth.token = Some("a|b%41".into());
        assert_eq!(posix(&r), "export ANTHROPIC_BASE_URL='http://[::1]:1/a%7Cb%41'");
        assert_eq!(r.client_setting(false).unwrap().summary(), "ANTHROPIC_BASE_URL=http://[::1]:1/***");
    }

    /// 令牌里的引号与 `$` 不能让粘贴出来的命令走样。
    #[test]
    fn shell_special_characters_survive() {
        let mut r = rule(Mode::Reverse, Some("https://api.anthropic.com"), "127.0.0.1:1");
        r.auth.kind = AuthKind::Token;
        r.auth.token = Some("it's$HOME".into());
        let setting = r.client_setting(true).unwrap();
        assert_eq!(
            setting.paste_text(Shell::Posix),
            r"export ANTHROPIC_BASE_URL='http://127.0.0.1:1/it'\''s$HOME'"
        );
        assert_eq!(
            setting.paste_text(Shell::PowerShell),
            "$env:ANTHROPIC_BASE_URL = 'http://127.0.0.1:1/it''s$HOME'"
        );
    }

    /// 反向模式的 Basic 认证：Claude Code 能另发首部，一并给出；别的客户端给一句提醒。
    #[test]
    fn reverse_basic_auth_needs_an_extra_header() {
        let mut r = rule(Mode::Reverse, Some("https://api.anthropic.com"), "127.0.0.1:1");
        r.auth = basic("alice", "s3cret");
        assert_eq!(
            posix(&r),
            "export ANTHROPIC_BASE_URL='http://127.0.0.1:1'\n\
             export ANTHROPIC_CUSTOM_HEADERS='Proxy-Authorization: Basic YWxpY2U6czNjcmV0'"
        );
        let masked = r.client_setting(false).unwrap();
        assert!(!masked.summary().contains("YWxp"), "{}", masked.summary());
        assert!(masked.notes.is_empty());

        r.target = Some("https://api.openai.com".into());
        assert_eq!(r.client_setting(true).unwrap().notes.len(), 1);
    }

    #[test]
    fn caveats_are_spelled_out() {
        let mut r = rule(Mode::Forward, None, "0.0.0.0:8443");
        r.tls = Some(TlsConfig { cert: "c".into(), key: "k".into() });
        let setting = r.client_setting(true).unwrap();
        assert_eq!(setting.url, "https://127.0.0.1:8443");
        assert_eq!(setting.notes.len(), 2);
        // 端口由系统分配，配置里看不出是几号。
        assert!(rule(Mode::Forward, None, "127.0.0.1:0").client_setting(true).is_none());
    }
}
