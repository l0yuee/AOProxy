//! 配置数据结构、读写与校验。
//!
//! 可省略的字段都带 `#[serde(default)]`，新版程序因此读得了旧文件；反过来不行：
//! 旧版程序见到不认识的字段会报错，而不是悄悄忽略它。
//! 配置文件路径由[`config_path`]确定。

mod client;
mod target;

pub use client::{ClientKind, ClientSetting, Shell};
pub(crate) use target::Target;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::i18n::Language;

/// 本程序能读写的配置文件版本号。升版本时递增。
pub const CONFIG_VERSION: u32 = 1;

/// 配置文件的完整内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// 文件格式版本，用于前向兼容检测。
    #[serde(default = "default_version")]
    pub version: u32,

    /// 全局应用设置。
    #[serde(default)]
    pub app: AppConfig,

    /// 转发规则列表。顺序保留，用于 GUI 显示。
    #[serde(default)]
    pub rules: Vec<Rule>,
}

/// 只认版本号、忽略其余一切字段，见 [`Config::load`]。
#[derive(Deserialize)]
struct VersionProbe {
    #[serde(default = "default_version")]
    version: u32,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

impl Config {
    /// 构造只含默认值的空配置，不含任何规则。
    pub fn default_empty() -> Self {
        Self {
            version: CONFIG_VERSION,
            app: AppConfig::default(),
            rules: Vec::new(),
        }
    }

    /// 构造示例配置，适合写到 `config init` 生成的文件中。
    pub fn example() -> Self {
        Self {
            version: CONFIG_VERSION,
            app: AppConfig::default(),
            rules: vec![
                Rule {
                    id: "claude".to_owned(),
                    name: "Claude Code".to_owned(),
                    enabled: true,
                    mode: Mode::Reverse,
                    listen: "127.0.0.1:8080".to_owned(),
                    target: Some("https://api.anthropic.com".to_owned()),
                    upstream: Upstream::default(),
                    tls: None,
                    auth: AuthConfig::default(),
                },
                Rule {
                    id: "codex".to_owned(),
                    name: "Codex".to_owned(),
                    enabled: false,
                    mode: Mode::Reverse,
                    listen: "127.0.0.1:8081".to_owned(),
                    target: Some("https://api.openai.com".to_owned()),
                    upstream: Upstream::default(),
                    tls: None,
                    auth: AuthConfig::default(),
                },
            ],
        }
    }

    /// 从文件读取并解析，自动检查版本号。
    pub fn load(path: &Path) -> Result<Self> {
        ConfigFile::load(path).map(|file| file.config)
    }

    fn parse(content: &str, path: &Path) -> Result<Self> {
        // 版本号先单独看：新版文件多半带着本程序不认识的字段，直接严格解析的话，
        // 报出来的是「未知字段」，而真正的原因是程序太旧。
        if let Ok(VersionProbe { version }) = toml::from_str(content) {
            if version != CONFIG_VERSION {
                return Err(Error::ConfigVersion {
                    found: version,
                    expected: CONFIG_VERSION,
                });
            }
        }
        let config: Self = toml::from_str(content).map_err(|e| Error::ConfigParse {
            path: path.to_owned(),
            source: e,
        })?;
        // ID 重复的文件不载入：启停、编辑、删除都按 ID 找规则，删一条会连另一条一起删掉。
        for (i, rule) in config.rules.iter().enumerate() {
            if config.rules[..i].iter().any(|earlier| earlier.id == rule.id) {
                return Err(Error::DuplicateRuleId(rule.id.clone()));
            }
        }
        Ok(config)
    }

    /// 写成配置文件时的内容。
    pub fn to_file_content(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// 序列化并写入文件，先写临时文件再原子重命名，防止写到一半崩溃导致配置损坏。
    pub fn save(&self, path: &Path) -> Result<()> {
        write_atomic(path, self.to_file_content()?.as_bytes())
    }

    /// 校验全部规则，返回首个错误。
    ///
    /// 只看配置本身，不读盘：证书文件在不在、配不配对由 [`Self::tls_problems`] 查，
    /// 启动时则由各条规则自己报错——一条规则的证书不见了，不该让其余规则也起不来。
    pub fn validate(&self) -> Result<()> {
        self.problems().into_iter().next().map_or(Ok(()), Err)
    }

    /// 全部规则的全部问题。未启用的规则也查：它随时可能被启用。
    pub fn problems(&self) -> Vec<Error> {
        let mut problems = Vec::new();
        for (i, rule) in self.rules.iter().enumerate() {
            problems.extend(rule.validate().err());
            for earlier in &self.rules[..i] {
                problems.extend(check_pair(earlier, rule).err());
            }
            // 一个圈只报一次，由圈上排在最前的那条报。
            if let Err(e) = self.check_loop(rule, |other| {
                self.rules[i..].iter().any(|r| r.id == other.id)
            }) {
                problems.push(e);
            }
        }
        problems
    }

    /// 顺着 `rule` 的出站方向走，看请求会不会绕回它自己。只考虑 `consider` 选中的规则。
    ///
    /// 规则的目标或上游若是另一条规则的端口，请求就进了那条规则；几条规则首尾相接的话，
    /// 一个请求会无限转下去，直到描述符用尽、所有规则一起停摆。
    pub(crate) fn check_loop(&self, rule: &Rule, consider: impl Fn(&Rule) -> bool) -> Result<()> {
        let mut current = rule;
        // 走过的规则数不会超过总数；超过说明绕进了一个不含 `rule` 的圈，由圈上的规则去报。
        for _ in 0..self.rules.len() {
            let Some(next) = self
                .rules
                .iter()
                .find(|r| r.id != current.id && consider(r) && current.dials(r))
            else {
                return Ok(());
            };
            if next.id == rule.id {
                return Err(Error::rule(rule.label(), crate::i18n::tr("valid.loop")));
            }
            current = next;
        }
        Ok(())
    }

    /// 只校验 `id` 这一条规则，以及它与其余规则之间的冲突。
    ///
    /// 改一条规则时用它而不是 [`Self::validate`]：别处若有一条坏规则（手改配置文件
    /// 留下的），不该连累这一条也存不了——两条都坏的话，就哪条也修不好了。
    pub fn validate_rule(&self, id: &str) -> Result<()> {
        let index = self
            .rules
            .iter()
            .position(|r| r.id == id)
            .ok_or_else(|| Error::UnknownRule(id.to_owned()))?;
        let rule = &self.rules[index];
        rule.validate()?;
        for (i, other) in self.rules.iter().enumerate() {
            if i != index {
                check_pair(other, rule)?;
            }
        }
        self.check_loop(rule, |_| true)
    }

    /// 返回启用的规则列表，保持原始顺序。
    pub fn enabled_rules(&self) -> Vec<&Rule> {
        self.rules.iter().filter(|r| r.enabled).collect()
    }

    /// 按 ID 查找规则（不区分是否启用）。
    pub fn rule(&self, id: &str) -> Option<&Rule> {
        self.rules.iter().find(|r| r.id == id)
    }

    /// 按 ID 查找并可变借用规则。
    pub fn rule_mut(&mut self, id: &str) -> Option<&mut Rule> {
        self.rules.iter_mut().find(|r| r.id == id)
    }

    /// 按 ID 覆盖同名规则，没有同名的就追加到末尾。不做校验。
    pub fn put_rule(&mut self, rule: Rule) {
        match self.rule_mut(&rule.id) {
            Some(slot) => *slot = rule,
            None => self.rules.push(rule),
        }
    }

    /// 逐条深度校验 TLS 证书与私钥是否配对，返回查出的全部问题。
    ///
    /// 与 [`Self::problems`] 分开：此处要读盘并做密钥解析，只在 `config check` 时调用。
    pub fn tls_problems(&self) -> Vec<Error> {
        self.rules
            .iter()
            .filter_map(|rule| {
                let e = rule.tls.as_ref()?.verify_pair().err()?;
                Some(Error::rule(rule.label(), e.localized()))
            })
            .collect()
    }
}

/// 一份从磁盘读来的配置，连同读到的原文。
///
/// 原文是之后判断「文件有没有在外面被改过」的依据，所以必须就是解析用的那一份：
/// 解析完再读一遍文件的话，两次之间的外部改动会被当成已知内容，随后被悄悄覆盖。
#[derive(Debug, Clone)]
pub struct ConfigFile {
    pub path: PathBuf,
    pub config: Config,
    /// `None` 表示文件还不存在。
    pub(crate) content: Option<Vec<u8>>,
}

impl ConfigFile {
    /// 读取并解析。
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|e| Error::ConfigRead {
            path: path.to_owned(),
            source: e,
        })?;
        Ok(Self {
            path: path.to_owned(),
            config: Config::parse(&content, path)?,
            content: Some(content.into_bytes()),
        })
    }

    /// 还没有这个文件：从 `config` 起步，第一次改动时才写盘。
    pub fn new(path: impl Into<PathBuf>, config: Config) -> Self {
        Self {
            path: path.into(),
            config,
            content: None,
        }
    }

    /// 把 `config` 写到 `path` 上，得到的就是写下去的那一份。
    pub fn create(path: &Path, config: Config) -> Result<Self> {
        let content = config.to_file_content()?.into_bytes();
        write_atomic(path, &content)?;
        Ok(Self {
            path: path.to_owned(),
            config,
            content: Some(content),
        })
    }
}

/// 全局应用设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    /// 界面语言。不写（`None`）表示跟随系统语言，用户在设置页选过之后才记下来。
    ///
    /// 不能在第一次存盘时把当时推测出的系统语言一并写进去：那样它就成了「用户的选择」，
    /// 系统语言再变也不跟了。实际使用的语言见 [`AppConfig::effective_language`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<Language>,

    /// 日志是否开启。
    #[serde(default)]
    pub logging_enabled: bool,

    /// 日志级别。
    #[serde(default)]
    pub log_level: LogLevel,

    /// 关闭窗口时隐藏到托盘（GUI 专用）。
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            language: None,
            logging_enabled: false,
            log_level: LogLevel::default(),
            minimize_to_tray: true,
        }
    }
}

impl AppConfig {
    /// 把即时生效的几项（界面语言、日志开关与级别）应用到本进程。
    pub fn apply(&self) {
        crate::i18n::set_language(self.effective_language());
        crate::log::set_logging_enabled(self.logging_enabled);
        crate::log::set_level(self.log_level);
    }

    /// 实际使用的界面语言：用户选过的优先，否则跟随系统（见 [`Language::detect`]）。
    pub fn effective_language(&self) -> Language {
        self.language.unwrap_or_else(Language::detect)
    }
}

fn default_true() -> bool {
    true
}

/// 日志级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn as_filter(self) -> tracing_subscriber::filter::LevelFilter {
        use tracing_subscriber::filter::LevelFilter;
        match self {
            Self::Error => LevelFilter::ERROR,
            Self::Warn => LevelFilter::WARN,
            Self::Info => LevelFilter::INFO,
            Self::Debug => LevelFilter::DEBUG,
            Self::Trace => LevelFilter::TRACE,
        }
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error => f.write_str("error"),
            Self::Warn => f.write_str("warn"),
            Self::Info => f.write_str("info"),
            Self::Debug => f.write_str("debug"),
            Self::Trace => f.write_str("trace"),
        }
    }
}

/// 一条转发规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// 规则唯一标识符，只允许字母、数字、连字符和下划线。
    pub id: String,

    /// 规则显示名称，仅用于界面与日志，可含任意文字。
    #[serde(default)]
    pub name: String,

    /// 规则的开关：`aoproxy run` 与 GUI 打开时启动开着的规则，GUI 的「启动」「停止」改的就是它。
    /// 配置里不写时视为关着——没有被明确打开过的规则不该自己跑起来。
    #[serde(default)]
    pub enabled: bool,

    /// 转发模式。必填：漏写时若默认成正向，写了 `target` 的规则就成了开放代理。
    pub mode: Mode,

    /// 监听地址，格式 `IP:端口`，另认 `localhost:端口`（即 127.0.0.1）。
    pub listen: String,

    /// 反向模式的目标地址（正向模式可省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,

    /// 出站上游配置。
    #[serde(default)]
    pub upstream: Upstream,

    /// 入站 TLS 配置（不填则明文）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsConfig>,

    /// 入站认证配置。
    #[serde(default)]
    pub auth: AuthConfig,
}

impl Rule {
    /// 报错与提示里怎么称呼这条规则：名称加 ID。
    ///
    /// 只说 ID 不行：界面上的 ID 多半是自动生成的（中文名称得到的是 `rule-2`），
    /// 用户没见过它；只说名称也不行，命令行的 `-r` 认的是 ID。
    pub fn label(&self) -> String {
        if self.name.is_empty() || self.name == self.id {
            self.id.clone()
        } else {
            format!("{} ({})", self.name, self.id)
        }
    }

    /// 返回规则的简短描述，用于日志前缀之后的 detail 字段。
    pub fn detail_str(&self) -> String {
        use crate::i18n::tr;
        let mode = tr(match self.mode {
            Mode::Forward => "mode.forward",
            Mode::Reverse => "mode.reverse",
        });
        let address = self.upstream.address.as_deref().unwrap_or("");
        let upstream = match self.upstream.kind {
            UpstreamKind::Direct => None,
            UpstreamKind::Http => Some(format!("{} {address}", tr("upstream.http"))),
            UpstreamKind::Https => Some(format!("{} {address}", tr("upstream.https"))),
            UpstreamKind::Socks5 => Some(format!("{} {address}", tr("upstream.socks5"))),
        };
        // 反向规则也要写明走不走上游：「我的流量有没有经过代理」是最常问的一句。
        let route = upstream.map_or_else(
            || tr("upstream.direct").to_owned(),
            |u| crate::i18n::tr_args("label.via", &[("upstream", &u)]),
        );
        let mut detail = match (self.mode, &self.target) {
            (Mode::Reverse, Some(target)) => format!("{mode} → {target} · {route}"),
            _ => format!("{mode} · {route}"),
        };
        if self.tls.is_some() {
            detail.push_str(" · TLS");
        }
        match self.auth.kind {
            AuthKind::None => {}
            AuthKind::Basic => detail.push_str(&format!(" · {}", tr("auth.basic"))),
            AuthKind::Token => detail.push_str(&format!(" · {}", tr("auth.token"))),
        }
        detail
    }

    /// 能跑、但多半不是用户本意的地方，已按当前语言给出。
    pub fn warnings(&self) -> Vec<&'static str> {
        use crate::i18n::tr;
        let mut out = Vec::new();
        let public = parse_listen(&self.listen).is_ok_and(|a| !a.ip().is_loopback());
        if self.auth.kind == AuthKind::None && public {
            out.push(tr("warn.public_no_auth"));
        }
        match self.mode {
            // 忽略它的话，用户以为只转发到一处，实际上哪儿都能去。
            Mode::Forward if self.target.is_some() => out.push(tr("warn.forward_target")),
            Mode::Reverse if self.target.as_deref().is_some_and(has_duplicate_v1) => {
                out.push(tr("warn.target_v1"));
            }
            _ => {}
        }
        if self.auth.kind == AuthKind::Basic
            && self.auth.username.as_deref().is_some_and(|u| u.contains(':'))
        {
            out.push(tr("warn.username_colon"));
        }
        out
    }

    /// 这条规则的出站连接是不是拨向 `other` 的监听端口。
    ///
    /// 正向直连规则拨到哪里由客户端决定，不算。本机的对外地址认不出来：监听 `0.0.0.0`、
    /// 目标写本机局域网 IP 的，这里查不出。
    fn dials(&self, other: &Rule) -> bool {
        let Ok(listen) = parse_listen(&other.listen) else {
            return false;
        };
        let (host, port) = if self.upstream.kind != UpstreamKind::Direct {
            match self.upstream.host_port() {
                Ok((host, port)) => (host.to_owned(), port),
                Err(_) => return false,
            }
        } else {
            match (self.mode, self.target.as_deref().map(Target::parse)) {
                (Mode::Reverse, Some(Ok(target))) => (target.host, target.port),
                _ => return false,
            }
        };
        if port != listen.port() {
            return false;
        }
        let loopback_listener = listen.ip().is_unspecified() || listen.ip().is_loopback();
        match host.parse::<std::net::IpAddr>() {
            Ok(ip) => {
                ip == listen.ip()
                    || (listen.ip().is_unspecified() && (ip.is_loopback() || ip.is_unspecified()))
                    // 拨 0.0.0.0 实际连的是本机回环。
                    || (ip.is_unspecified() && loopback_listener)
            }
            Err(_) => host.eq_ignore_ascii_case("localhost") && loopback_listener,
        }
    }

    /// 除去名称与启用开关，两条规则的转发行为是否相同。只改了这两项时不必重启规则。
    pub(crate) fn same_service(&self, other: &Rule) -> bool {
        Rule {
            name: other.name.clone(),
            enabled: other.enabled,
            ..self.clone()
        } == *other
    }

    /// 校验规则字段的合法性。
    pub fn validate(&self) -> Result<()> {
        let id = &self.id;
        let label = &self.label();

        // ID 非空且只含合法字符
        if id.is_empty() {
            return Err(Error::rule(id, crate::i18n::tr("valid.id_empty")));
        }
        if !id.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_') {
            return Err(Error::rule(id, crate::i18n::tr("valid.id_charset")));
        }

        // 监听地址可解析
        parse_listen(&self.listen).map_err(|_| {
            Error::rule(label, crate::i18n::tr("valid.listen_invalid"))
        })?;

        // 反向模式必须有目标
        if self.mode == Mode::Reverse {
            let target = self
                .target
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    Error::rule(label, crate::i18n::tr("valid.target_required"))
                })?;
            Target::parse(target).map_err(|key| Error::rule(label, crate::i18n::tr(key)))?;
        }

        // 上游
        self.upstream.validate(label)?;

        // 认证
        self.auth.validate(label, self.mode)?;

        // 不能转发给自己
        if self.dials(self) {
            return Err(Error::rule(label, crate::i18n::tr("valid.loop")));
        }

        Ok(())
    }
}

/// 目标是 Anthropic 的 API 却带了 `/v1`：客户端自己会加，拼出来就成了 `/v1/v1/messages`。
fn has_duplicate_v1(target: &str) -> bool {
    Target::parse(target).is_ok_and(|t| {
        t.host.contains("anthropic") && (t.base_path == "/v1" || t.base_path.starts_with("/v1/"))
    })
}

/// 两条规则之间的约束：ID 不得重复，监听地址不得重叠。
pub(crate) fn check_pair(first: &Rule, second: &Rule) -> Result<()> {
    if first.id == second.id {
        return Err(Error::DuplicateRuleId(second.id.clone()));
    }
    if let (Ok(a), Ok(b)) = (parse_listen(&first.listen), parse_listen(&second.listen)) {
        if listen_overlaps(a, b) {
            return Err(Error::ListenConflict {
                first: first.label(),
                second: second.label(),
                // 两边写法不同时（0.0.0.0 与 127.0.0.1）都说出来，否则看不出哪里冲突。
                addr: if a == b { a.to_string() } else { format!("{a} / {b}") },
            });
        }
    }
    Ok(())
}

/// 两个监听地址是否抢同一个端口。`0.0.0.0:P` 与 `127.0.0.1:P` 也算：Linux 上后一个
/// 绑不上，别的平台上即便都绑上了，请求落到哪条规则也说不清。
/// `[::]:P` 在 Windows 之外还包着 IPv4，与该端口上的任何地址都冲突。
/// 端口 0 由系统分配，彼此不冲突。
fn listen_overlaps(a: SocketAddr, b: SocketAddr) -> bool {
    let covers = |wide: SocketAddr, other: SocketAddr| {
        wide.ip().is_unspecified()
            && (wide.is_ipv4() == other.is_ipv4() || (wide.is_ipv6() && !cfg!(windows)))
    };
    a.port() == b.port()
        && a.port() != 0
        && (a.ip() == b.ip() || covers(a, b) || covers(b, a))
}

/// 转发模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// 正向代理：目的地由客户端请求决定。
    Forward,
    /// 反向代理：所有请求转发到固定目标 URL。
    Reverse,
}

/// 出站上游配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    /// 上游类型。整个小节可以省略（即直连），写了小节就必须写明类型：
    /// 漏写时若默认成直连，填好的上游地址会被悄悄绕过，暴露真实 IP。
    pub kind: UpstreamKind,

    /// 上游地址，`direct` 时为空。格式 `host:port`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,

    /// 上游认证用户名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,

    /// 上游认证密码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl Upstream {
    /// 返回 `(host, port)` 或错误。仅 `direct` 之外的类型调用。
    pub fn host_port(&self) -> Result<(&str, u16)> {
        let addr = self.address.as_deref().unwrap_or("");
        parse_host_port(addr).map_err(|_| Error::InvalidAddress(addr.to_owned()))
    }

    /// 上游凭据。用户名与密码都留空等于没有凭据。
    pub(crate) fn credentials(&self) -> Option<(&str, &str)> {
        match (self.username.as_deref(), self.password.as_deref()) {
            (Some(""), Some("")) => None,
            (Some(u), Some(p)) => Some((u, p)),
            _ => None,
        }
    }

    fn validate(&self, rule: &str) -> Result<()> {
        use crate::i18n::tr;
        if self.kind != UpstreamKind::Direct {
            let addr = self.address.as_deref().unwrap_or("");
            parse_host_port(addr).map_err(|_| {
                Error::rule(rule, tr("valid.upstream_address"))
            })?;
        }
        match (&self.username, &self.password) {
            (Some(_), None) | (None, Some(_)) => {
                return Err(Error::rule(rule, tr("valid.upstream_auth")));
            }
            _ => {}
        }
        // SOCKS5 的用户名密码各用一个字节表示长度，且不得为空（RFC 1929）。
        if self.kind == UpstreamKind::Socks5 {
            if let Some((u, p)) = self.credentials() {
                if !(1..=255).contains(&u.len()) || !(1..=255).contains(&p.len()) {
                    return Err(Error::rule(rule, tr("valid.upstream_socks_auth")));
                }
            }
        }
        Ok(())
    }
}

/// 上游代理类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamKind {
    /// 直连目标，不经过任何代理。
    #[default]
    Direct,
    /// HTTP CONNECT 代理（明文）。
    Http,
    /// HTTP CONNECT 代理（TLS）。
    Https,
    /// SOCKS5 代理。
    Socks5,
}

/// 入站 TLS 配置（可选）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// PEM 格式证书链文件路径。
    pub cert: PathBuf,
    /// PEM 格式私钥文件路径。
    pub key: PathBuf,
}

impl TlsConfig {
    /// 读出证书与私钥，确认二者能组成可用的 TLS 配置。
    ///
    /// 要读盘解析，所以不在 [`Config::validate`] 里跑，由 `aoproxy config check` 与
    /// GUI 保存规则时显式调用；规则启动时会再查一遍。
    ///
    /// 错误原样来自 TLS 层（`err.tls_file_read` / `err.tls_no_cert` / `err.tls_no_key` /
    /// `err.tls`），已带文件路径，调用方按需补规则上下文。
    pub fn verify_pair(&self) -> Result<()> {
        crate::engine::tls::build_acceptor(self).map(|_| ())
    }
}

/// 入站认证配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// 认证类型。整个小节可以省略（即不认证），写了小节就必须写明类型：
    /// 漏写时若默认成不认证，填好的用户名密码形同虚设，端口对谁都敞开。
    pub kind: AuthKind,

    /// Basic 认证用户名 / SOCKS5 用户名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,

    /// Basic 认证密码 / SOCKS5 密码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,

    /// 反向模式路径令牌（置于 URL 路径第一段）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl AuthConfig {
    fn validate(&self, rule: &str, mode: Mode) -> Result<()> {
        use crate::i18n::tr;
        match self.kind {
            AuthKind::None => {}
            AuthKind::Basic => match (&self.username, &self.password) {
                // Basic 凭据在第一个冒号处切分，用户名里带冒号就永远对不上。正向模式放行：
                // SOCKS5 客户端分开发送两项，照样能登录（另见 [`Rule::warnings`]）。
                (Some(u), Some(_)) if u.contains(':') && mode == Mode::Reverse => {
                    return Err(Error::rule(rule, tr("valid.auth_username_colon")));
                }
                (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => {}
                _ => {
                    return Err(Error::rule(
                        rule,
                        tr("valid.auth_basic_incomplete"),
                    ));
                }
            },
            AuthKind::Token => {
                if mode != Mode::Reverse {
                    return Err(Error::rule(
                        rule,
                        tr("valid.auth_token_forward"),
                    ));
                }
                let token = self.token.as_deref().unwrap_or("");
                if token.is_empty() {
                    return Err(Error::rule(
                        rule,
                        tr("valid.auth_token_empty"),
                    ));
                }
                if !token.bytes().all(is_token_byte) {
                    return Err(Error::rule(rule, tr("valid.auth_token_charset")));
                }
            }
        }
        Ok(())
    }
}

/// 入站认证类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthKind {
    /// 无认证。
    #[default]
    None,
    /// HTTP Basic 认证（正向/反向均可）。
    Basic,
    /// 路径令牌（仅反向模式）。
    Token,
}

// ─────────────── 路径工具 ───────────────

/// 返回平台默认的配置文件路径。
///
/// - Windows: `%APPDATA%\AOProxy\config\config.toml`
/// - Linux: `~/.config/aoproxy/config.toml`
/// - macOS: `~/Library/Application Support/AOProxy/config.toml`
pub fn config_path() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "AOProxy")
        .ok_or(Error::ConfigDirUnavailable)?;
    Ok(dirs.config_dir().join("config.toml"))
}

/// 位置文件名，与默认配置文件同目录。
///
/// 记录「配置文件放在别处」：GUI 设置页里换了配置文件后写这里，此后 GUI 与 CLI 都照着
/// 它找配置；删掉它就回到默认位置。这件事不能记在配置文件本身里：得先知道配置文件在哪，
/// 才读得到它。
const LOCATION_FILE: &str = "location.toml";

/// 当前生效的配置文件路径：显式给出的（命令行 `-c`）优先，其次是位置文件里记下的，
/// 最后是 [`config_path`] 给出的平台默认位置。
pub fn resolve_config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_owned());
    }
    let default = config_path()?;
    Ok(read_location(&default.with_file_name(LOCATION_FILE))?.unwrap_or(default))
}

/// 记下配置文件的新位置。`path` 就是默认位置时删掉位置文件，回到从没改过的状态。
pub fn set_config_location(path: &Path) -> Result<()> {
    let default = config_path()?;
    write_location(&default.with_file_name(LOCATION_FILE), path, &default)
}

/// 位置文件的内容。
#[derive(Serialize, Deserialize)]
struct Location {
    /// 配置文件的完整路径。
    config: PathBuf,
}

/// 读位置文件。文件不存在返回 `None`；存在却读不了、写坏了都报错，
/// 而不是悄悄退回默认位置——那样改的就不是用户以为的那份配置了。
fn read_location(file: &Path) -> Result<Option<PathBuf>> {
    let content = match std::fs::read_to_string(file) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::ConfigRead {
                path: file.to_owned(),
                source: e,
            })
        }
    };
    let location: Location = toml::from_str(&content).map_err(|e| Error::ConfigParse {
        path: file.to_owned(),
        source: e,
    })?;
    // 手写进去的相对路径按位置文件所在目录解析，与当前工作目录无关。
    Ok(Some(match file.parent() {
        Some(dir) if location.config.is_relative() => dir.join(location.config),
        _ => location.config,
    }))
}

fn write_location(file: &Path, path: &Path, default: &Path) -> Result<()> {
    let write_err = |e| Error::ConfigWrite {
        path: file.to_owned(),
        source: e,
    };
    if path == default {
        return match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(write_err(e)),
            _ => Ok(()),
        };
    }

    let body = toml::to_string(&Location {
        config: path.to_owned(),
    })?;
    let content = format!(
        "# AOProxy 配置文件的位置，由图形界面的设置页写入。删掉本文件即回到默认位置。\n\
         # Where AOProxy keeps its config file, set from the GUI. Delete this file to use the default location.\n\
         {body}"
    );
    write_atomic(file, content.as_bytes())
}

// ─────────────── 内部辅助 ───────────────

/// 先写临时文件再原子改名：写到一半崩溃也不会留下半截文件。
///
/// 目标若是符号链接（dotfiles 仓库里常见），写到它指向的文件上：直接改名会把链接本身
/// 换成一个普通文件，链接那头从此不再更新。
fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let path = resolve_symlink(path);
    // 临时文件是实现细节，报错一律说用户认得的那个路径。
    let write_err = |source| Error::ConfigWrite {
        path: path.clone(),
        source,
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(write_err)?;
    }
    let tmp = tmp_path(&path);
    write_tmp(&tmp, content, &path)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| {
            // 临时文件里有密码，失败了不能留在那里。
            let _ = std::fs::remove_file(&tmp);
            write_err(e)
        })
}

/// 跟随符号链接找到真正要写的文件，链接指向的文件还不存在时也认。
fn resolve_symlink(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        // 不是链接就保持原样：Windows 上 canonicalize 会换成 `\\?\` 开头的写法。
        let is_link = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
        return if is_link { real } else { path.to_owned() };
    }
    let mut current = path.to_owned();
    // 上限只为防链接成环。
    for _ in 0..16 {
        let Ok(next) = std::fs::read_link(&current) else {
            break;
        };
        current = match current.parent() {
            Some(dir) => dir.join(next),
            None => next,
        };
    }
    current
}

/// 能不经百分号编码直接写进 URL 路径段的字节（RFC 3986 的 pchar，外加 `%`）。
fn is_path_segment_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@%".contains(&b)
}

/// 令牌里能用的字节。`/`、`?`、`#` 会把它截断，空白与非 ASCII 字符各客户端处理不一；
/// 其余的有些客户端原样发、有些编码后发，两种写法认证时都认。
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_graphic() && !b"/?#".contains(&b)
}

/// 保存用的临时文件：在原文件名后追加 `.tmp`。不用 `with_extension` 替换扩展名，
/// 否则 `a.toml` 与 `a.conf` 会撞到同一个临时文件上。
fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

/// 写入临时文件并落盘。
///
/// 配置里有代理密码，所以权限在写入内容之前就定好：Unix 上沿用原文件的权限位
/// （用户收紧过的不能被放宽回 umask 的默认值），原文件不存在时用 0600。
/// 上次崩溃遗留的同名临时文件保留着它自己的权限，所以不能只靠创建时的 mode。
///
/// `sync_all` 之后才改名：否则断电时可能改名已生效、内容却还没写下去，留下一个空配置。
fn write_tmp(tmp: &Path, content: &[u8], original: &Path) -> std::io::Result<()> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = std::fs::metadata(original)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0o600);
        options.mode(mode);
        mode
    };
    #[cfg(not(unix))]
    let _ = original;

    let mut file = options.open(tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    file.write_all(content)?;
    file.sync_all()
}

/// 解析监听地址。`localhost` 按 127.0.0.1 处理；别的主机名不收——
/// 该监听哪块网卡得由用户写明，不能取决于当时的 DNS。
pub fn parse_listen(s: &str) -> std::result::Result<SocketAddr, std::net::AddrParseError> {
    match s.rsplit_once(':') {
        Some((host, port)) if host.eq_ignore_ascii_case("localhost") => {
            SocketAddr::from_str(&format!("127.0.0.1:{port}"))
        }
        _ => SocketAddr::from_str(s),
    }
}

/// [`parse_host_port`] 的逆运算：IPv6 字面量补上方括号，`::1` + 443 → `[::1]:443`。
pub(crate) fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub(crate) fn parse_host_port(s: &str) -> std::result::Result<(&str, u16), ()> {
    // "host:port" — host 可含方括号（IPv6）
    let (host, port_str) = if s.starts_with('[') {
        // IPv6 literal
        let close = s.find(']').ok_or(())?;
        let rest = &s[close + 1..];
        let port_str = rest.strip_prefix(':').ok_or(())?;
        (&s[1..close], port_str)
    } else {
        let colon = s.rfind(':').ok_or(())?;
        (&s[..colon], &s[colon + 1..])
    };
    // 不带方括号的主机里不能再有冒号（裸写的 IPv6、多带的 `user:pass@`）；
    // 斜杠、@ 之类说明整条 URL 被填了进来，当主机名去解析只会得到莫名其妙的 DNS 错误。
    let bracketed = s.starts_with('[');
    let bad = |c: char| c.is_whitespace() || c.is_control() || "/@[]?#\\".contains(c);
    if host.is_empty() || host.contains(bad) || (!bracketed && host.contains(':')) {
        return Err(());
    }
    // `parse` 认 `+80`，端口不该这么写。
    if !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    match port_str.parse() {
        Ok(port) if port != 0 => Ok((host, port)),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_validates() {
        Config::example().validate().expect("example config should be valid");
    }

    #[test]
    fn empty_config_validates() {
        Config::default_empty().validate().expect("empty config should be valid");
    }

    #[test]
    fn duplicate_id_detected() {
        let mut c = Config::default_empty();
        c.rules.push(Rule {
            id: "a".to_owned(),
            name: "".to_owned(),
            enabled: true,
            mode: Mode::Reverse,
            listen: "127.0.0.1:9001".to_owned(),
            target: Some("https://api.anthropic.com".to_owned()),
            upstream: Upstream::default(),
            tls: None,
            auth: AuthConfig::default(),
        });
        c.rules.push(Rule {
            id: "a".to_owned(),
            name: "".to_owned(),
            enabled: true,
            mode: Mode::Reverse,
            listen: "127.0.0.1:9002".to_owned(),
            target: Some("https://api.openai.com".to_owned()),
            upstream: Upstream::default(),
            tls: None,
            auth: AuthConfig::default(),
        });
        assert!(matches!(c.validate(), Err(Error::DuplicateRuleId(_))));
    }

    #[test]
    fn listen_conflict_detected() {
        let mut c = Config::default_empty();
        for (id, port) in [("a", 9010), ("b", 9010)] {
            c.rules.push(Rule {
                id: id.to_owned(),
                name: "".to_owned(),
                enabled: true,
                mode: Mode::Reverse,
                listen: format!("127.0.0.1:{port}"),
                target: Some("https://api.anthropic.com".to_owned()),
                upstream: Upstream::default(),
                tls: None,
                auth: AuthConfig::default(),
            });
        }
        assert!(matches!(c.validate(), Err(Error::ListenConflict { .. })));
    }

    #[test]
    fn parse_host_port_ipv4() {
        assert_eq!(parse_host_port("example.com:8080"), Ok(("example.com", 8080)));
    }

    #[test]
    fn parse_host_port_ipv6() {
        assert_eq!(parse_host_port("[::1]:1234"), Ok(("::1", 1234)));
    }

    /// 每个字段都填上、且都不是默认值的配置，用来查有没有字段在存取时丢了。
    fn full_config() -> Config {
        let mut c = Config::default_empty();
        c.app = AppConfig {
            language: Some(Language::EnUs),
            logging_enabled: true,
            log_level: LogLevel::Trace,
            minimize_to_tray: false,
        };
        c.rules.push(Rule {
            id: "full".to_owned(),
            name: "名称 \"quoted\"".to_owned(),
            enabled: true,
            mode: Mode::Reverse,
            listen: "[::1]:9001".to_owned(),
            target: Some("https://api.example.com/base".to_owned()),
            upstream: Upstream {
                kind: UpstreamKind::Socks5,
                address: Some("proxy.example.com:1080".to_owned()),
                username: Some("user".to_owned()),
                password: Some("p\\ass\n".to_owned()),
            },
            tls: Some(TlsConfig { cert: "/c.pem".into(), key: "/k.pem".into() }),
            auth: AuthConfig {
                kind: AuthKind::Basic,
                username: Some("alice".to_owned()),
                password: Some("s3cret".to_owned()),
                token: Some("tok".to_owned()),
            },
        });
        c
    }

    #[test]
    fn round_trip_toml() {
        for original in [Config::example(), full_config()] {
            let parsed: Config = toml::from_str(&original.to_file_content().unwrap()).unwrap();
            assert_eq!(parsed, original);
        }
    }

    /// 拨号地址指回自己的规则会把一个请求无限转下去，直到描述符用尽。
    #[test]
    fn rule_that_dials_itself_rejected() {
        let loops = |listen: &str, target: &str| {
            let mut r = valid_reverse_rule("a", 1);
            r.listen = listen.to_owned();
            r.target = Some(target.to_owned());
            r.validate().is_err()
        };
        assert!(loops("127.0.0.1:9001", "http://127.0.0.1:9001"));
        assert!(loops("127.0.0.1:9001", "http://localhost:9001/v1"));
        assert!(loops("0.0.0.0:9001", "http://127.0.0.1:9001"));
        assert!(loops("[::]:9001", "http://[::1]:9001"));
        assert!(!loops("127.0.0.1:9001", "http://127.0.0.1:9002"));
        assert!(!loops("127.0.0.1:443", "https://api.example.com"));

        // 走上游时拨的是上游，目标是什么都不要紧。
        let mut r = valid_reverse_rule("a", 9001);
        r.target = Some("http://127.0.0.1:9001".to_owned());
        r.upstream = Upstream {
            kind: UpstreamKind::Http,
            address: Some("proxy.example.com:3128".to_owned()),
            ..Default::default()
        };
        assert!(r.validate().is_ok());
        r.upstream.address = Some("127.0.0.1:9001".to_owned());
        assert!(r.validate().is_err());
    }

    #[test]
    fn rules_that_dial_each_other_rejected() {
        let to = |id: &str, port: u16, next: u16| Rule {
            target: Some(format!("http://localhost:{next}")),
            ..valid_reverse_rule(id, port)
        };
        let mut c = Config::default_empty();
        // 入口 x 通向 a → b → c → a 这个圈，它自己不在圈上。
        c.rules = vec![to("x", 1, 2), to("a", 2, 3), to("b", 3, 4), to("c", 4, 2)];
        let problems = c.problems();
        assert_eq!(problems.len(), 1, "一个圈只报一次：{problems:?}");
        assert!(matches!(&problems[0], Error::RuleInvalid { id, .. } if id == "a"));
        assert!(c.validate_rule("c").is_err());

        c.rules[3].target = Some("http://localhost:5".to_owned());
        assert!(c.problems().is_empty());
    }

    /// 两条规则同一个 ID 时，按 ID 删一条会连另一条一起删掉，所以不载入。
    #[test]
    fn duplicate_id_is_not_loaded() {
        let dir = scratch_dir("dup");
        let path = dir.join("config.toml");
        let mut c = Config::default_empty();
        c.rules = vec![valid_reverse_rule("a", 1), valid_reverse_rule("a", 2)];
        c.save(&path).unwrap();
        assert!(matches!(Config::load(&path), Err(Error::DuplicateRuleId(id)) if id == "a"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn questionable_settings_are_warned_about() {
        let count = |edit: fn(&mut Rule)| {
            let mut r = valid_reverse_rule("a", 1);
            edit(&mut r);
            r.warnings().len()
        };
        assert_eq!(count(|_| {}), 0);
        assert_eq!(count(|r| r.listen = "0.0.0.0:1".into()), 1);
        assert_eq!(count(|r| r.mode = Mode::Forward), 1); // 带着目标地址
        assert_eq!(count(|r| r.target = Some("https://api.anthropic.com/v1/messages".into())), 1);
        assert_eq!(count(|r| r.target = Some("https://api.openai.com/v1".into())), 0);
        assert_eq!(
            count(|r| {
                r.listen = "0.0.0.0:1".into();
                r.auth = AuthConfig {
                    kind: AuthKind::Token,
                    token: Some("t".into()),
                    ..Default::default()
                };
            }),
            0
        );
    }

    /// 启动日志与规则卡片上的那句说明要提到 TLS 与认证。
    #[test]
    fn detail_mentions_tls_and_auth() {
        let detail = full_config().rules[0].detail_str();
        assert!(detail.contains("https://api.example.com/base") && detail.contains("· TLS ·"), "{detail}");
        assert!(!detail.contains("s3cret"), "{detail}");
    }

    /// 漏写类型字段不能悄悄变成「不认证」「直连」「正向」。
    #[test]
    fn missing_kind_or_mode_is_an_error() {
        let rule = |body: &str| {
            toml::from_str::<Config>(&format!(
                "version = 1\n[[rules]]\nid = \"a\"\nlisten = \"127.0.0.1:1\"\n{body}"
            ))
        };
        assert!(rule("mode = \"forward\"\n").is_ok());
        assert!(rule("target = \"https://h\"\n").is_err());
        assert!(rule("mode = \"forward\"\n[rules.auth]\nusername = \"u\"\npassword = \"p\"\n").is_err());
        assert!(rule("mode = \"forward\"\n[rules.upstream]\naddress = \"h:1\"\n").is_err());
    }

    /// 新版本的文件要报「版本不支持」，而不是「未知字段」。
    #[test]
    fn newer_version_is_reported_before_unknown_fields() {
        let dir = scratch_dir("version");
        let path = dir.join("config.toml");
        std::fs::write(&path, "version = 2\n[brand_new]\nx = 1\n").unwrap();
        assert!(matches!(
            Config::load(&path),
            Err(Error::ConfigVersion { found: 2, .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upstream_address_table() {
        for good in ["h:1", "127.0.0.1:7890", "[::1]:1080"] {
            assert!(parse_host_port(good).is_ok(), "{good}");
        }
        for bad in ["http://127.0.0.1:7890", "u:p@h:1", "::1:1080", "h:0", "h h:1", "h/x:1", "h:", "h:+1", ":1"] {
            assert!(parse_host_port(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn overlapping_listen_addresses_conflict() {
        let overlaps = |a: &str, b: &str| {
            listen_overlaps(parse_listen(a).unwrap(), parse_listen(b).unwrap())
        };
        assert!(overlaps("0.0.0.0:80", "127.0.0.1:80"));
        assert!(overlaps("localhost:80", "127.0.0.1:80"));
        assert!(overlaps("[::]:80", "[::1]:80"));
        assert!(!overlaps("127.0.0.1:80", "127.0.0.2:80"));
        assert!(!overlaps("0.0.0.0:80", "127.0.0.1:81"));
        assert!(!overlaps("127.0.0.1:0", "127.0.0.1:0"));
        // `[::]` 在 Windows 之外也收 IPv4 连接。
        assert_eq!(overlaps("[::]:80", "127.0.0.1:80"), !cfg!(windows));
    }

    /// 永远对不上的凭据在保存时就该拒绝。
    #[test]
    fn credentials_that_can_never_match_rejected() {
        let check = |auth: AuthConfig| {
            let mut r = valid_reverse_rule("ok", 9111);
            r.auth = auth;
            r.validate().is_ok()
        };
        let token = |t: &str| AuthConfig {
            kind: AuthKind::Token,
            token: Some(t.to_owned()),
            ..Default::default()
        };
        assert!(check(token("aZ9-._~=+|[]{}%")));
        for bad in ["a/b", "a?b", "x y", "tök", "a#b"] {
            assert!(!check(token(bad)), "{bad}");
        }
        let colon = AuthConfig {
            kind: AuthKind::Basic,
            username: Some("a:b".to_owned()),
            password: Some("p".to_owned()),
            token: None,
        };
        assert!(!check(colon.clone()));
        // 正向模式下 SOCKS5 客户端分开发送用户名与密码，能对上，只给一句提醒。
        let mut r = valid_reverse_rule("ok", 9111);
        r.mode = Mode::Forward;
        r.target = None;
        r.auth = colon;
        assert!(r.validate().is_ok());
        assert_eq!(r.warnings().len(), 1);
    }

    /// 改一条规则时，别处的坏规则不碍事；自己有问题仍然要报。
    #[test]
    fn validate_rule_ignores_unrelated_problems() {
        let mut c = Config::default_empty();
        c.rules.push(valid_reverse_rule("good", 9120));
        let mut bad = valid_reverse_rule("bad", 9121);
        bad.target = None;
        c.rules.push(bad);
        assert!(c.validate().is_err());
        assert!(c.validate_rule("good").is_ok());
        assert!(c.validate_rule("bad").is_err());
        c.rules[1] = valid_reverse_rule("bad", 9120);
        assert!(matches!(c.validate_rule("good"), Err(Error::ListenConflict { .. })));
    }

    /// 证书不见了只影响它自己那条规则，不该让整份配置都用不了。
    #[test]
    fn missing_certificate_is_not_a_validation_error() {
        let mut c = Config::default_empty();
        let mut r = valid_reverse_rule("tls", 9122);
        r.tls = Some(TlsConfig {
            cert: "/nonexistent/cert.pem".into(),
            key: "/nonexistent/key.pem".into(),
        });
        c.rules.push(r);
        c.validate().expect("validate 不读盘");
        assert_eq!(c.tls_problems().len(), 1);
    }

    /// 链接指向的文件还没建出来时，也要写到那头去，链接本身保持原样。
    #[cfg(unix)]
    #[test]
    fn save_through_dangling_symlink() {
        let dir = scratch_dir("symlink");
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink("real.toml", &link).unwrap();
        Config::example().save(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(dir.join("real.toml").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 改名失败时不能留下含密码的临时文件。
    #[test]
    fn failed_save_removes_temporary_file() {
        let dir = scratch_dir("tmp");
        let path = dir.join("config.toml");
        std::fs::create_dir(&path).unwrap(); // 目标是目录，改名必然失败
        assert!(Config::example().save(&path).is_err());
        assert!(!dir.join("config.toml.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 辅助 ──────────────────────────────────────────────

    fn valid_reverse_rule(id: &str, port: u16) -> Rule {
        Rule {
            id: id.to_owned(),
            name: String::new(),
            enabled: true,
            mode: Mode::Reverse,
            listen: format!("127.0.0.1:{port}"),
            target: Some("https://api.anthropic.com".to_owned()),
            upstream: Upstream::default(),
            tls: None,
            auth: AuthConfig::default(),
        }
    }

    // ── Rule::validate 分支 ────────────────────────────────

    #[test]
    fn rule_id_empty_rejected() {
        let mut r = valid_reverse_rule("ok", 9100);
        r.id = String::new();
        assert!(r.validate().is_err());
    }

    #[test]
    fn rule_id_invalid_charset_rejected() {
        let mut r = valid_reverse_rule("ok", 9101);
        r.id = "bad id!".to_owned();
        assert!(r.validate().is_err());
    }

    #[test]
    fn rule_listen_invalid_rejected() {
        let mut r = valid_reverse_rule("ok", 9102);
        r.listen = "not-an-address".to_owned();
        assert!(r.validate().is_err());
    }

    #[test]
    fn rule_reverse_missing_target_rejected() {
        let mut r = valid_reverse_rule("ok", 9103);
        r.target = None;
        assert!(r.validate().is_err());
    }

    #[test]
    fn rule_target_missing_scheme_rejected() {
        let mut r = valid_reverse_rule("ok", 9104);
        r.target = Some("api.anthropic.com".to_owned());
        assert!(r.validate().is_err());
    }

    #[test]
    fn rule_target_missing_host_rejected() {
        let mut r = valid_reverse_rule("ok", 9105);
        r.target = Some("https://".to_owned());
        assert!(r.validate().is_err());
    }

    #[test]
    fn upstream_non_direct_missing_address_rejected() {
        let mut r = valid_reverse_rule("ok", 9106);
        r.upstream = Upstream {
            kind: UpstreamKind::Http,
            address: None,
            username: None,
            password: None,
        };
        assert!(r.validate().is_err());
    }

    #[test]
    fn upstream_only_username_rejected() {
        let mut r = valid_reverse_rule("ok", 9107);
        r.upstream = Upstream {
            kind: UpstreamKind::Direct,
            address: None,
            username: Some("user".to_owned()),
            password: None,
        };
        assert!(r.validate().is_err());
    }

    #[test]
    fn auth_basic_incomplete_rejected() {
        let mut r = valid_reverse_rule("ok", 9108);
        r.auth = AuthConfig {
            kind: AuthKind::Basic,
            username: Some("user".to_owned()),
            password: None,
            token: None,
        };
        assert!(r.validate().is_err());
    }

    #[test]
    fn auth_token_in_forward_mode_rejected() {
        let mut r = valid_reverse_rule("ok", 9109);
        r.mode = Mode::Forward;
        r.target = None;
        r.auth = AuthConfig {
            kind: AuthKind::Token,
            username: None,
            password: None,
            token: Some("secret".to_owned()),
        };
        assert!(r.validate().is_err());
    }

    #[test]
    fn auth_token_empty_rejected() {
        let mut r = valid_reverse_rule("ok", 9110);
        r.auth = AuthConfig {
            kind: AuthKind::Token,
            username: None,
            password: None,
            token: Some(String::new()),
        };
        assert!(r.validate().is_err());
    }

    // ── save / reload ──────────────────────────────────────

    #[test]
    fn save_and_reload_round_trip() {
        let dir = scratch_dir("reload");
        let path = dir.join("config.toml");
        full_config().save(&path).expect("save should succeed");
        assert_eq!(Config::load(&path).expect("load should succeed"), full_config());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 默认值 ─────────────────────────────────────────────

    /// 规则没写 `enabled` 时视为未启用。
    #[test]
    fn rule_enabled_defaults_to_false() {
        let cfg: Config = toml::from_str(
            "version = 1\n[[rules]]\nid = \"a\"\nmode = \"forward\"\nlisten = \"127.0.0.1:1\"\n",
        )
        .unwrap();
        assert!(!cfg.rules[0].enabled);
        assert!(cfg.enabled_rules().is_empty());
    }

    /// 没选过语言就不写 `language`，存盘也不会把推测出的系统语言固定下来；
    /// 选过的原样读写。
    #[test]
    fn language_is_only_stored_once_chosen() {
        let unset = AppConfig::default();
        assert_eq!(unset.language, None);
        let text = toml::to_string(&unset).unwrap();
        assert!(!text.contains("language"), "{text}");
        let back: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.language, None);

        let chosen = AppConfig {
            language: Some(Language::EnUs),
            ..AppConfig::default()
        };
        let back: AppConfig = toml::from_str(&toml::to_string(&chosen).unwrap()).unwrap();
        assert_eq!(back.language, Some(Language::EnUs));
        assert_eq!(back.effective_language(), Language::EnUs);
    }

    // ── 配置文件位置 ────────────────────────────────────────

    /// 每个用例一个独立的临时目录，名字带进程号与纳秒，并行跑也不会撞。
    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aoproxy_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn location_round_trip_and_reset() {
        let dir = scratch_dir("location");
        let file = dir.join(LOCATION_FILE);
        let default = dir.join("config.toml");
        // 带空格与反斜杠的路径在 TOML 里要正确转义，读回来得一字不差。
        let custom = dir.join("my configs").join(r"a\b.toml");

        assert_eq!(read_location(&file).unwrap(), None, "没有位置文件时用默认位置");

        write_location(&file, &custom, &default).unwrap();
        assert_eq!(read_location(&file).unwrap(), Some(custom));

        // 换回默认位置等于删掉位置文件。
        write_location(&file, &default, &default).unwrap();
        assert!(!file.exists());
        assert_eq!(read_location(&file).unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn location_relative_path_is_relative_to_its_file() {
        let dir = scratch_dir("location_rel");
        let file = dir.join(LOCATION_FILE);
        std::fs::write(&file, "config = \"sub/aoproxy.toml\"\n").unwrap();
        assert_eq!(read_location(&file).unwrap(), Some(dir.join("sub/aoproxy.toml")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 位置文件写坏了要报出来，不能悄悄退回默认位置去改另一份配置。
    #[test]
    fn location_malformed_is_an_error() {
        let dir = scratch_dir("location_bad");
        let file = dir.join(LOCATION_FILE);
        std::fs::write(&file, "config = \n").unwrap();
        assert!(matches!(read_location(&file), Err(Error::ConfigParse { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_path_wins() {
        let explicit = Path::new("/somewhere/else.toml");
        assert_eq!(resolve_config_path(Some(explicit)).unwrap(), explicit);
    }

    /// 配置里有密码。新建的文件只给属主读写；用户手动收紧过的权限，
    /// 保存（写临时文件再改名）之后也不能被悄悄放宽回 umask 的默认值。
    #[cfg(unix)]
    #[test]
    fn save_keeps_config_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "aoproxy_perm_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let path = dir.join("config.toml");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        Config::example().save(&path).expect("首次保存");
        assert_eq!(mode(&path), 0o600, "新建的配置文件不该对其他用户可读");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        Config::example().save(&path).expect("再次保存");
        assert_eq!(mode(&path), 0o640, "保存后应当沿用文件原有的权限");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
