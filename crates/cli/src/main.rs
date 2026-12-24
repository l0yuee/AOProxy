//! AOProxy 命令行界面。
//!
//! 子命令：
//!   run    — 启动代理规则并保持运行直到 Ctrl+C
//!   config — 管理配置文件（path / init / check / show）

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Arg, ArgAction, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use aoproxy_core::engine::DRAIN_LIMIT;
use aoproxy_core::i18n::{tr, tr_args};
use aoproxy_core::{config, i18n, log as aolog, Config, Engine, Error, Language, LogLevel, Mode};

/// 命令行参数有误时的退出码，与 clap 自己报错时一致。
const USAGE_ERROR: u8 = 2;

// ─────────────── 顶层 CLI ───────────────

/// AI Agent 代理转发工具
///
/// 这里各处的文档注释同时是中文帮助的底稿；实际显示的帮助按界面语言取自词条
/// `help.<参数名>`，见 [`localize_help`]。
///
/// 不带子命令时等同于 `aoproxy run`，直接按配置文件启动全部已启用的规则。
#[derive(Parser)]
#[command(
    name = "aoproxy",
    about = "AI Agent 代理转发工具",
    long_about = None,
    version,
    propagate_version = true,
    args_conflicts_with_subcommands = true,
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// 裸调用（`aoproxy -r claude`）时的 run 参数。
    #[command(flatten)]
    run: RunArgs,
}

/// `Run` 比 `Config` 大出十来个 clap 字段，clippy 会提示 `large_enum_variant`。
/// 这里不装箱：整个进程只在 `main` 的栈上构造这一个值，随即按值交给 `run` /
/// `config_cmd`，多出的几十字节没有代价；而 clap 的 derive 不为 `Box<T>` 实现
/// `Args`，装箱要么换成手写解析，要么再加一层 newtype，都比这条提示更碍事。
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// 启动代理规则（Ctrl+C 优雅退出）
    Run(RunArgs),
    /// 管理配置文件
    Config(ConfigArgs),
}

// ─────────────── run 参数 ───────────────

#[derive(Args)]
struct RunArgs {
    /// 配置文件路径（省略时使用平台默认位置）
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// 只启动指定规则（可重复；省略时启动全部已启用规则）
    #[arg(short, long = "rule", value_name = "ID")]
    rules: Vec<String>,

    /// 日志级别
    #[arg(long, value_enum, value_name = "LEVEL", default_value = "info", ignore_case = true)]
    log_level: Level,

    /// 静默模式：不输出日志，启动失败的原因仍会报出来
    #[arg(short, long)]
    quiet: bool,

    // ── 临时规则：给出 --listen 即不读配置文件 ──
    /// 临时规则的监听地址 主机:端口（给出本项则忽略配置文件中的规则）
    #[arg(long, value_name = "ADDR", conflicts_with_all = ["config", "rules"])]
    listen: Option<String>,

    /// 临时规则的转发模式
    #[arg(
        long,
        value_enum,
        value_name = "MODE",
        default_value = "forward",
        ignore_case = true,
        requires = "listen"
    )]
    mode: RuleMode,

    /// 临时规则的目标地址（reverse 模式必填），如 https://api.anthropic.com
    #[arg(long, value_name = "URL", requires = "listen")]
    target: Option<String>,

    /// 临时规则的入站 Basic 认证，格式 用户名:密码
    #[arg(long, value_name = "USER:PASS", requires = "listen", conflicts_with = "auth_token")]
    auth: Option<String>,

    /// 临时规则的入站认证路径令牌（仅 reverse 模式）
    #[arg(long, value_name = "TOKEN", requires = "listen")]
    auth_token: Option<String>,

    /// 临时规则的入站 TLS 证书链文件（PEM）
    #[arg(long, value_name = "FILE", requires = "listen", requires = "tls_key")]
    tls_cert: Option<PathBuf>,

    /// 临时规则的入站 TLS 私钥文件（PEM）
    #[arg(long, value_name = "FILE", requires = "listen", requires = "tls_cert")]
    tls_key: Option<PathBuf>,

    /// 临时规则的出站上游，如 socks5://user:pass@host:1080
    #[arg(long, value_name = "URL", requires = "listen")]
    upstream: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Level {
    Error,
    #[value(alias = "warning")]
    Warn,
    Info,
    Debug,
    Trace,
}

impl From<Level> for LogLevel {
    fn from(level: Level) -> Self {
        match level {
            Level::Error => Self::Error,
            Level::Warn => Self::Warn,
            Level::Info => Self::Info,
            Level::Debug => Self::Debug,
            Level::Trace => Self::Trace,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum RuleMode {
    Forward,
    Reverse,
}

// ─────────────── config 参数 ───────────────

#[derive(Args)]
struct ConfigArgs {
    #[command(subcommand)]
    action: ConfigAction,

    /// 配置文件路径（省略时使用平台默认位置）
    #[arg(short, long, value_name = "FILE", global = true)]
    config: Option<PathBuf>,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// 打印配置文件路径
    Path,
    /// 生成示例配置文件（文件已存在则报错）
    Init,
    /// 校验配置文件
    Check,
    /// 打印当前配置（TOML 格式）
    Show,
}

// ─────────────── 入口 ───────────────

#[tokio::main]
async fn main() -> ExitCode {
    // 先定语言再解析参数：帮助也要用它。
    i18n::set_language(Language::detect());
    aoproxy_core::engine::raise_fd_limit();
    let matches = localized_command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    match cli.command {
        Some(Command::Run(args)) => run(args).await,
        Some(Command::Config(args)) => config_cmd(args),
        // 裸 `aoproxy`：按配置文件跑全部已启用规则。
        None => run(cli.run).await,
    }
}

/// 整个命令行，帮助已换成当前界面语言。
fn localized_command() -> clap::Command {
    // `help` 子命令是 clap 在 build 时才添上的，之后才改得到它的说明。
    fn localize_help_command(cmd: clap::Command) -> clap::Command {
        cmd.mut_subcommands(|sub| match sub.get_name() {
            "help" => sub.about(tr("help.cmd_help")),
            _ => localize_help_command(sub),
        })
    }
    let mut cmd = localize_help(Cli::command());
    cmd.build();
    localize_help_command(cmd)
}

/// 把帮助换成当前界面语言的：命令取 `help.cmd_<名字>`，参数取 `help.<参数名>`。
///
/// 连同 clap 自带的标题、`-h` / `-V` 与「默认值、可选值」的标注一起换掉，否则中文帮助里
/// 夹着半页英文。可选值与默认值写在词条正文里。
fn localize_help(cmd: clap::Command) -> clap::Command {
    let about = tr(&format!("help.cmd_{}", cmd.get_name()));
    let flag = |id: &'static str, short: char, action: ArgAction| {
        Arg::new(id).short(short).long(id).action(action)
    };
    cmd.about(about)
        .long_about(None::<&str>)
        .disable_help_flag(true)
        .disable_version_flag(true)
        .arg(flag("help", 'h', ArgAction::Help))
        .arg(flag("version", 'V', ArgAction::Version))
        .subcommand_help_heading(tr("help.heading_commands"))
        .help_template(format!("{{about}}\n\n{} {{usage}}\n\n{{all-args}}", tr("help.heading_usage")))
        .mut_args(|arg| {
            let help = tr(&format!("help.{}", arg.get_id()));
            let takes_value = arg.get_action().takes_values();
            arg.help(help)
                .long_help(None::<&str>)
                .help_heading(tr("help.heading_options"))
                .hide_possible_values(takes_value)
                .hide_default_value(takes_value)
        })
        .mut_subcommands(localize_help)
}

/// 往标准错误写一行。`eprintln!` 在写不出去时（终端已关闭）会 panic。
fn print_err(text: &str) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

fn print_error(reason: &str) {
    print_err(&tr_args("cli.error", &[("reason", reason)]));
}

/// 报错并给出失败的退出码。
fn fail(reason: &str) -> ExitCode {
    print_error(reason);
    ExitCode::FAILURE
}

/// 读配置失败：文件不存在时多给一句怎么生成配置的提示。`path` 是 `-c` 给出的路径。
fn fail_load(e: &Error, path: Option<&Path>) -> ExitCode {
    print_error(&e.localized());
    if matches!(e, Error::ConfigRead { source, .. } if source.kind() == std::io::ErrorKind::NotFound)
    {
        print_err(&tr_args(
            "cli.config_missing_hint",
            &[("command", &command_line("aoproxy config init", path))],
        ));
    }
    ExitCode::FAILURE
}

/// 提示里的命令：带着 `-c` 来的，下一步也得带着它，否则操作的是另一个文件。
fn command_line(command: &str, path: Option<&Path>) -> String {
    match path {
        Some(path) => format!("{command} -c \"{}\"", path.display()),
        None => command.to_owned(),
    }
}

/// 往标准输出写结果。`println!` 在对端关闭管道（`config show | head`）时会 panic。
fn print_out(text: &str) -> ExitCode {
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => fail(&e.to_string()),
    }
}

// ─────────────── run ───────────────

async fn run(args: RunArgs) -> ExitCode {
    // 初始化日志（CLI 模式，不传 buffer）。静默时各处的 tracing 调用自然不输出。
    aolog::init(!args.quiet, args.log_level.into(), None);

    // --listen 给出时走临时规则，整个配置文件不参与。
    let (config, cfg_path) = if args.listen.is_some() {
        let built = build_ad_hoc_config(&args)
            .and_then(|config| config.validate().map(|()| config).map_err(|e| e.localized()));
        match built {
            Ok(config) => (config, None),
            Err(e) => {
                print_error(&e);
                return ExitCode::from(USAGE_ERROR);
            }
        }
    } else {
        // 配置文件不存在就报错退出，而不是当成空配置：那样什么都没监听，
        // 进程却一直挂着，`-c` 路径写错了也看不出来。
        let path = match config::resolve_config_path(args.config.as_deref()) {
            Ok(path) => path,
            Err(e) => return fail(&e.localized()),
        };
        match Config::load(&path) {
            Ok(config) => (config, Some(path)),
            Err(e) => return fail_load(&e, args.config.as_deref()),
        }
    };

    tracing::info!(
        "{}",
        tr_args(
            "log.banner",
            &[("app", aoproxy_core::APP_NAME), ("version", aoproxy_core::VERSION)]
        )
    );
    if let Some(path) = &cfg_path {
        tracing::info!("{}", tr_args("log.config_path", &[("path", &path.display().to_string())]));
    }

    // 创建引擎。CLI 不改配置，故不关联配置文件路径。规则由引擎在启动时逐条检查：
    // 一条写坏了只影响它自己，没启用的写成什么样都不碍事。要一次查全用 `config check`。
    let engine = Engine::new(config);

    let errors = if args.rules.is_empty() {
        engine.start_enabled().await
    } else {
        let mut ids = args.rules.clone();
        ids.sort();
        ids.dedup();
        let mut errs = Vec::new();
        for id in ids {
            if let Err(e) = engine.start_rule(&id).await {
                errs.push((id, e));
            }
        }
        errs
    };

    // 启动失败的原因引擎已写进日志。静默模式下日志是关的，得另外报出来：
    // 「静默」是不要日志，不是连为什么没跑起来都不说。ID 写错则根本没进引擎的日志。
    let mut unknown = false;
    for (_, e) in &errors {
        unknown |= matches!(e, Error::UnknownRule(_));
        if args.quiet || matches!(e, Error::UnknownRule(_)) {
            print_error(&e.localized());
        }
    }
    if unknown {
        let ids: Vec<String> = engine.config().rules.into_iter().map(|r| r.id).collect();
        print_err(&tr_args("cli.known_rules", &[("ids", &ids.join(", "))]));
    }

    // 一条规则都没跑起来就退出，而不是守着一个空进程等 Ctrl+C：在 systemd 下那看起来
    // 一切正常（active），实际什么都没在监听，Restart=on-failure 也无从介入。
    let running = engine.running_count();
    if running == 0 {
        print_err(tr(if errors.is_empty() { "cli.no_rules" } else { "cli.all_failed" }));
        return ExitCode::FAILURE;
    }
    log_hints(&engine);
    tracing::info!("{}", tr_args("cli.running", &[("count", &running.to_string())]));

    // 信号处理先装好再等：收尾期间的第二次 Ctrl+C 也由它接住。
    let mut signals = ShutdownSignals::new();
    signals.recv().await;

    tracing::info!("{}", tr("log.shutdown"));
    engine.stop_all().await;
    let active = engine.active_connections();
    if active > 0 {
        tracing::info!(
            "{}",
            tr_args(
                "log.draining",
                &[
                    ("count", &active.to_string()),
                    ("secs", &DRAIN_LIMIT.as_secs().to_string()),
                ]
            )
        );
        tokio::select! {
            _ = engine.drain() => {}
            _ = signals.recv() => {}
        }
    }
    ExitCode::SUCCESS
}

/// 对跑起来的规则：提醒多半不是本意的设置，再告诉用户客户端该填什么。
///
/// 客户端设置只说监听本机的规则：对外监听的，客户端多半在别的机器上，该用哪个地址
/// 这里不知道。
fn log_hints(engine: &Engine) {
    for rule in &engine.config().rules {
        if engine.rule_status(&rule.id) != Some(aoproxy_core::RuleStatus::Running) {
            continue;
        }
        for warning in rule.warnings() {
            tracing::warn!(rule_id = %rule.id, "{warning}");
        }
        if !config::parse_listen(&rule.listen).is_ok_and(|addr| addr.ip().is_loopback()) {
            continue;
        }
        if let Some(setting) = rule.client_setting(false) {
            let text = tr_args("log.client_setting", &[("setting", &setting.summary())]);
            tracing::info!(rule_id = %rule.id, "{text}");
        }
    }
}

/// 要求退出的信号：Ctrl+C，Unix 上还有 SIGTERM。
struct ShutdownSignals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    fn new() -> Self {
        Self {
            #[cfg(unix)]
            term: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("无法注册 SIGTERM"),
        }
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = self.term.recv() => {}
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await.expect("无法注册 Ctrl+C");
    }
}

// ─────────────── config 子命令 ───────────────

fn config_cmd(args: ConfigArgs) -> ExitCode {
    let explicit = args.config.as_deref();
    let path = match config::resolve_config_path(explicit) {
        Ok(path) => path,
        Err(e) => return fail(&e.localized()),
    };
    match args.action {
        ConfigAction::Path => print_out(&format!("{}\n", path.display())),
        ConfigAction::Init => config_init(&path, explicit),
        ConfigAction::Check => config_check(&path, explicit),
        ConfigAction::Show => match Config::load(&path) {
            Ok(cfg) => match cfg.to_file_content() {
                Ok(text) => print_out(&text),
                Err(e) => fail(&e.localized()),
            },
            Err(e) => fail_load(&e, explicit),
        },
    }
}

fn config_init(path: &Path, explicit: Option<&Path>) -> ExitCode {
    let shown = path.display().to_string();
    if path.exists() {
        print_err(&tr_args("cli.config_exists", &[("path", &shown)]));
        print_err(tr("cli.config_exists_hint"));
        return ExitCode::FAILURE;
    }
    match Config::example().save(path) {
        Ok(()) => print_out(&format!(
            "{}\n{}\n",
            tr_args("cli.config_written", &[("path", &shown)]),
            tr_args(
                "cli.config_written_hint",
                &[("command", &command_line("aoproxy run", explicit))]
            )
        )),
        Err(e) => fail(&e.localized()),
    }
}

fn config_check(path: &Path, explicit: Option<&Path>) -> ExitCode {
    let cfg = match Config::load(path) {
        Ok(cfg) => cfg,
        Err(e) => return fail_load(&e, explicit),
    };
    for rule in &cfg.rules {
        for warning in rule.warnings() {
            print_err(&tr_args(
                "cli.config_warning",
                &[("rule", &rule.label()), ("reason", warning)],
            ));
        }
    }
    // 先查字段与跨规则约束，再读证书确认私钥配对。有几处问题就报几处，免得改一处跑一遍。
    let mut problems = cfg.problems();
    problems.extend(cfg.tls_problems());
    if !problems.is_empty() {
        for e in &problems {
            print_err(&tr_args("cli.config_invalid", &[("reason", &e.localized())]));
        }
        return ExitCode::FAILURE;
    }
    let enabled = cfg.enabled_rules().len();
    if enabled == 0 {
        // 配置本身没错，但 `aoproxy run` 会因此退出，得提醒一声。
        print_err(tr("cli.no_rules"));
    }
    print_out(&format!(
        "{}\n",
        tr_args(
            "cli.config_ok",
            &[
                ("count", &cfg.rules.len().to_string()),
                ("enabled", &enabled.to_string()),
            ]
        )
    ))
}

// ─────────────── 临时规则 ───────────────

/// 由命令行参数拼出一份只含一条规则的配置，不读也不写配置文件。
///
/// 字段校验交给 [`Config::validate`]：`--mode reverse` 缺 `--target`、监听地址写错
/// 这类问题在那里统一报，文案与配置文件里写错时一致。
fn build_ad_hoc_config(args: &RunArgs) -> Result<Config, String> {
    use aoproxy_core::{AuthConfig, AuthKind, Rule};

    // 命令行参数对本机所有用户可见（`ps`），凭据因此也可以走环境变量；两边都给时
    // 以命令行为准。不用 clap 的 env 支持：那样变量设着却没用 --listen 时会报错。
    //
    // 每项都连同它的来处一起记着，写错了才说得清该改哪里。
    let given = |value: &Option<String>, option: &'static str| value.clone().map(|v| (option, v));
    let mut auth_arg = given(&args.auth, "--auth");
    let mut token_arg = given(&args.auth_token, "--auth-token");
    if auth_arg.is_none() && token_arg.is_none() {
        auth_arg = from_env("AOPROXY_AUTH", std::env::var_os("AOPROXY_AUTH"))?;
        token_arg = from_env("AOPROXY_AUTH_TOKEN", std::env::var_os("AOPROXY_AUTH_TOKEN"))?;
    }
    let upstream_arg = match given(&args.upstream, "--upstream") {
        Some(upstream) => Some(upstream),
        None => from_env("AOPROXY_UPSTREAM", std::env::var_os("AOPROXY_UPSTREAM"))?,
    };

    let listen = args.listen.clone().unwrap_or_default();

    let mode = match args.mode {
        RuleMode::Forward => Mode::Forward,
        RuleMode::Reverse => Mode::Reverse,
    };
    // 正向模式的目的地由客户端决定。忽略这个参数的话，用户以为只转发到一处，
    // 实际上哪儿都能去。
    if mode == Mode::Forward && args.target.is_some() {
        return Err(tr("cli.target_needs_reverse").to_owned());
    }

    let auth = match (&auth_arg, &token_arg) {
        // 命令行上的冲突 clap 已经挡住，这里是两个环境变量都设了。
        (Some(_), Some(_)) => return Err(tr("cli.auth_conflict").to_owned()),
        (Some((source, pair)), None) => {
            let (user, pass) = pair
                .split_once(':')
                .ok_or_else(|| tr_args("cli.auth_format", &[("source", source)]))?;
            AuthConfig {
                kind: AuthKind::Basic,
                username: Some(user.to_owned()),
                password: Some(pass.to_owned()),
                token: None,
            }
        }
        (None, Some((_, token))) => AuthConfig {
            kind: AuthKind::Token,
            username: None,
            password: None,
            token: Some(token.clone()),
        },
        (None, None) => AuthConfig::default(),
    };

    // 证书与私钥成对给出由 clap 保证。
    let tls = match (&args.tls_cert, &args.tls_key) {
        (Some(cert), Some(key)) => Some(aoproxy_core::TlsConfig {
            cert: cert.clone(),
            key: key.clone(),
        }),
        _ => None,
    };

    let upstream = match &upstream_arg {
        Some((source, url)) => parse_upstream_url(url)
            .map_err(|key| tr_args(key, &[("source", source)]))?,
        None => aoproxy_core::Upstream::default(),
    };

    let rule = Rule {
        id: "cli".to_owned(),
        name: String::new(),
        enabled: true,
        mode,
        listen,
        target: args.target.clone(),
        upstream,
        tls,
        auth,
    };

    let mut config = Config::default_empty();
    config.rules.push(rule);
    Ok(config)
}

/// 读一个装凭据或上游的环境变量，没设返回 `None`。
///
/// 设了却是空的或不是 UTF-8 必须报错：密钥文件没读到、变量名拼错时常是这样，当成没设的话，
/// 端口就悄无声息地不设防了。
fn from_env(
    name: &'static str,
    value: Option<std::ffi::OsString>,
) -> Result<Option<(&'static str, String)>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value.into_string() {
        Ok(text) if !text.is_empty() => Ok(Some((name, text))),
        _ => Err(tr_args("cli.env_unusable", &[("name", name)])),
    }
}

/// 解析 `scheme://[user:pass@]host:port` 形式的上游地址。用户名密码按百分号编码解码，
/// 与 curl、`HTTPS_PROXY` 的习惯一致。
///
/// 出错时返回词条键，不附原文：里面可能有密码。
fn parse_upstream_url(url: &str) -> Result<aoproxy_core::Upstream, &'static str> {
    use aoproxy_core::{Upstream, UpstreamKind};

    if url.eq_ignore_ascii_case("direct") {
        return Ok(Upstream::default());
    }
    let (scheme, rest) = url.split_once("://").ok_or("cli.upstream_format")?;

    let kind = match scheme.to_ascii_lowercase().as_str() {
        "direct" => return Ok(Upstream::default()),
        "http" => UpstreamKind::Http,
        "https" => UpstreamKind::Https,
        "socks5" | "socks5h" => UpstreamKind::Socks5,
        _ => return Err("cli.upstream_scheme"),
    };

    // 凭据与地址之间用最后一个 '@' 分隔：密码里可能含 '@'，主机名不会。
    let (credentials, address) = match rest.rsplit_once('@') {
        Some((cred, addr)) => (Some(cred), addr),
        None => (None, rest),
    };
    let address = address.strip_suffix('/').unwrap_or(address);
    if address.is_empty() {
        return Err("cli.upstream_format");
    }

    let (username, password) = match credentials {
        Some(cred) => {
            let (u, p) = cred.split_once(':').ok_or("cli.upstream_auth_format")?;
            let decode = |s| aoproxy_core::percent::decode(s).ok_or("cli.upstream_encoding");
            (Some(decode(u)?), Some(decode(p)?))
        }
        None => (None, None),
    };

    Ok(Upstream {
        kind,
        address: Some(address.to_owned()),
        username,
        password,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aoproxy_core::UpstreamKind;

    /// 临时规则选项不能在漏写 --listen 时被忽略，尤其是认证与 TLS 参数。
    #[test]
    fn ad_hoc_options_require_listen() {
        for prefix in [vec!["aoproxy"], vec!["aoproxy", "run"]] {
            for (option, value) in [
                ("--mode", "forward"),
                ("--target", "https://example.com"),
                ("--auth", "user:password"),
                ("--auth-token", "secret"),
                ("--upstream", "socks5://127.0.0.1:1080"),
            ] {
                let mut argv = prefix.clone();
                argv.extend([option, value]);
                let error = match Cli::try_parse_from(&argv) {
                    Err(error) => error,
                    Ok(_) => panic!("{argv:?} must require --listen"),
                };
                assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
                assert!(error.to_string().contains("--listen"));

                argv.extend(["--listen", "127.0.0.1:8080"]);
                assert!(Cli::try_parse_from(&argv).is_ok(), "{argv:?}");
            }
        }
    }

    /// 默认 mode 不应要求 --listen；正常的配置文件调用继续生效。
    #[test]
    fn config_run_does_not_require_listen() {
        for argv in [
            vec!["aoproxy"],
            vec!["aoproxy", "run"],
            vec!["aoproxy", "-c", "config.toml", "--rule", "claude"],
            vec!["aoproxy", "run", "-c", "config.toml", "--quiet"],
            vec!["aoproxy", "config", "check", "-c", "config.toml"],
        ] {
            assert!(Cli::try_parse_from(&argv).is_ok(), "{argv:?}");
        }
    }

    // ── parse_upstream_url ─────────────────────────────────

    #[test]
    fn upstream_direct_ignores_rest() {
        let u = parse_upstream_url("direct://whatever:1080").unwrap();
        assert_eq!(u.kind, UpstreamKind::Direct);
        assert_eq!(u.address, None);
    }

    #[test]
    fn upstream_socks5_without_credentials() {
        let u = parse_upstream_url("socks5://127.0.0.1:1080").unwrap();
        assert_eq!(u.kind, UpstreamKind::Socks5);
        assert_eq!(u.address.as_deref(), Some("127.0.0.1:1080"));
        assert_eq!(u.username, None);
        assert_eq!(u.password, None);
    }

    #[test]
    fn upstream_socks5h_is_socks5() {
        assert_eq!(
            parse_upstream_url("socks5h://127.0.0.1:1080").unwrap().kind,
            UpstreamKind::Socks5
        );
    }

    #[test]
    fn upstream_scheme_is_case_insensitive() {
        assert_eq!(
            parse_upstream_url("SOCKS5://127.0.0.1:1080").unwrap().kind,
            UpstreamKind::Socks5
        );
    }

    #[test]
    fn upstream_http_and_https_kinds() {
        assert_eq!(
            parse_upstream_url("http://proxy:8080").unwrap().kind,
            UpstreamKind::Http
        );
        assert_eq!(
            parse_upstream_url("https://proxy:8443").unwrap().kind,
            UpstreamKind::Https
        );
    }

    /// 密码里的 '@' 不能把地址切错——按最后一个 '@' 分隔正是为了这个。
    #[test]
    fn upstream_password_may_contain_at_sign() {
        let u = parse_upstream_url("socks5://user:p@ss@127.0.0.1:1080").unwrap();
        assert_eq!(u.address.as_deref(), Some("127.0.0.1:1080"));
        assert_eq!(u.username.as_deref(), Some("user"));
        assert_eq!(u.password.as_deref(), Some("p@ss"));
    }

    #[test]
    fn upstream_missing_scheme_rejected() {
        assert!(parse_upstream_url("127.0.0.1:1080").is_err());
    }

    #[test]
    fn upstream_unknown_scheme_rejected() {
        assert!(parse_upstream_url("ftp://127.0.0.1:21").is_err());
    }

    #[test]
    fn upstream_empty_address_rejected() {
        assert!(parse_upstream_url("socks5://user:pass@").is_err());
        assert!(parse_upstream_url("socks5://").is_err());
    }

    #[test]
    fn upstream_credentials_without_colon_rejected() {
        assert!(parse_upstream_url("socks5://useronly@127.0.0.1:1080").is_err());
    }

    /// 用户名密码里的特殊字符按百分号编码写，与 curl 一致。
    #[test]
    fn upstream_credentials_are_percent_decoded() {
        let u = parse_upstream_url("http://us%40er:p%25%3A@h:1/").unwrap();
        assert_eq!(u.address.as_deref(), Some("h:1"));
        assert_eq!(u.username.as_deref(), Some("us@er"));
        assert_eq!(u.password.as_deref(), Some("p%:"));
        assert!(parse_upstream_url("http://u:100%@h:1").is_err());
    }

    #[test]
    fn upstream_errors_do_not_echo_the_password() {
        for url in ["socks5:/u:SECRET@h:1", "socks5://u:SECRET@", "SECRET://h", "http://u:SECRET%@h:1"] {
            let e = parse_upstream_url(url).unwrap_err();
            assert!(!e.contains("SECRET"), "{e}");
        }
    }

    /// 设了却用不了的凭据变量必须报错，且说得出是哪个：当成没设就等于不设防。
    #[test]
    fn unusable_environment_is_an_error() {
        assert_eq!(from_env("X", None), Ok(None));
        assert_eq!(from_env("X", Some("u:p".into())), Ok(Some(("X", "u:p".to_owned()))));
        assert!(from_env("X", Some("".into())).unwrap_err().contains('X'));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bytes = std::ffi::OsString::from_vec(vec![b'u', b':', 0xff]);
            assert!(from_env("X", Some(bytes)).is_err());
        }
    }

    // ── 参数 ───────────────────────────────────────────────

    /// 写错的级别与模式当场报错，而不是悄悄换成默认值。
    #[test]
    fn invalid_choices_are_rejected() {
        assert!(Cli::try_parse_from(["aoproxy", "--log-level", "verbose"]).is_err());
        assert!(Cli::try_parse_from(["aoproxy", "--listen", "h:1", "--mode", "x"]).is_err());
        for level in ["warning", "WARN", "Trace"] {
            assert!(Cli::try_parse_from(["aoproxy", "--log-level", level]).is_ok(), "{level}");
        }
    }

    #[test]
    fn contradicting_options_are_rejected() {
        for extra in [
            vec!["-c", "x.toml"],
            vec!["-r", "a"],
            vec!["--auth", "u:p", "--auth-token", "t"],
            vec!["--tls-cert", "c.pem"],
            vec!["--tls-key", "k.pem"],
        ] {
            let mut argv = vec!["aoproxy", "--listen", "127.0.0.1:1"];
            argv.extend(extra);
            assert!(Cli::try_parse_from(&argv).is_err(), "{argv:?}");
        }
    }

    /// 每个命令与参数在两种语言里都有帮助词条；缺词条时 `tr` 会原样返回键名。
    #[test]
    fn help_is_fully_localized() {
        fn check(cmd: &clap::Command) {
            let about = cmd.get_about().map(ToString::to_string).unwrap_or_default();
            assert!(!about.is_empty() && !about.starts_with("help."), "{about}");
            if cmd.get_name() == "help" {
                return; // 它底下是各命令的副本
            }
            for arg in cmd.get_arguments() {
                let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
                assert!(!help.is_empty() && !help.starts_with("help."), "{}", arg.get_id());
            }
            cmd.get_subcommands().for_each(check);
        }
        for lang in Language::ALL {
            i18n::set_language(lang);
            check(&localized_command());
            // clap 自己的一致性检查，平时只在真正解析参数时才跑。
            localized_command().debug_assert();
        }
    }
}
