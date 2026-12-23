//! 代理引擎：管理多条规则的生命周期。
//!
//! [`Engine`] 持有全部规则的运行状态，提供启动、停止和查询接口。
//! 每条规则在独立的 tokio 任务中运行，通过 [`CancellationToken`] 优雅停止。

// 除监听器（集成测试直接驱动它）外都不对外公开：没人用的代码编译器才看得出来。
pub(crate) mod auth;
pub(crate) mod counter;
pub(crate) mod forward;
pub(crate) mod http_relay;
pub mod listener;
pub(crate) mod reverse;
pub(crate) mod tls;
pub(crate) mod upstream;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{AppConfig, Config, Rule};
use crate::error::{Error, Result};
use crate::status::Stats;

/// 等监听任务退出的上限。正常是瞬间的事，上限只防万一。
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// 连接的 TCP 选项：关掉 Nagle；打开保活。
///
/// 对端断电、休眠或 NAT 表项过期时不会有 FIN 送来，没有保活的话，空闲的隧道会永远占着
/// 两个描述符，活跃连接数也再不归零。保活还让 NAT 不至于在模型长时间思考时掐断连接。
/// 这不是应用层的空闲超时：只要对端还在，安静多久都行。
fn tune_socket(stream: &tokio::net::TcpStream) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(15));
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
    let _ = stream.set_nodelay(true);
}

/// 单条规则的运行状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleStatus {
    Stopped,
    Starting,
    Running,
    /// 启动失败，附面向用户的原因（按失败当时的界面语言）。
    Failed(String),
}

impl std::fmt::Display for RuleStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => f.write_str("stopped"),
            Self::Starting => f.write_str("starting"),
            Self::Running => f.write_str("running"),
            Self::Failed(reason) => write!(f, "failed: {reason}"),
        }
    }
}

/// 单条规则的完整运行时状态（状态 + 统计）。
pub struct RuleState {
    pub status: RuleStatus,
    pub stats: Arc<Stats>,
    /// 取消令牌，调用 `cancel()` 即停止该规则。
    cancel: Option<CancellationToken>,
    handle: Option<JoinHandle<()>>,
    /// 启动代数：每次启动与每次叫停都加一。
    ///
    /// 启动要先绑定端口（await），监听任务退出时要回写状态，这两处都拿自己记下的
    /// 代数与当前值核对：对不上说明这期间规则已被叫停、删除或重新启动过，手里的
    /// 那份状态已经不归自己管。否则旧任务收尾时会把新实例的状态改成已停止、清掉
    /// 新实例的取消令牌。
    generation: u64,
}

impl std::fmt::Debug for RuleState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuleState")
            .field("status", &self.status)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl RuleState {
    fn new() -> Self {
        Self {
            status: RuleStatus::Stopped,
            stats: Arc::new(Stats::new()),
            cancel: None,
            handle: None,
            generation: 0,
        }
    }
}

type StateMap = HashMap<String, RuleState>;

/// 代理引擎：进程级单例，管理全部规则的生命周期。
pub struct Engine {
    config: Arc<RwLock<Config>>,
    states: Arc<RwLock<StateMap>>,
    /// 配置文件路径。`None` 表示这份配置不来自磁盘（CLI 的临时规则、单元测试），
    /// 此时改动只存在于内存中，[`Engine::persist`] 静默跳过写盘。
    /// GUI 可以换用另一个配置文件（[`Engine::switch_config`]），所以带锁。
    config_path: RwLock<Option<PathBuf>>,
    /// 配置文件上次读入或写出时的内容，`None` 表示当时还没有这个文件。写盘前拿它与
    /// 磁盘上的比对，发现有人在外面改过就不覆盖。
    ///
    /// 这把锁同时让一切配置改动排队：改 `config` 必须先拿到它。锁序是它在前、
    /// `config` 在后；写盘期间不占 `config`，界面读配置不会被磁盘拖住。
    disk: Mutex<Option<Vec<u8>>>,
    /// 改动运行状态的操作（启停、增删改、换配置）逐个进行。交错的话，停止还没释放端口
    /// 就又启动，会撞上自己的旧监听；或者拿着换掉之前的旧定义启动。
    /// 用异步锁：等监听任务退出时让出运行时线程。它不可重入，持锁的代码只能调
    /// `*_locked` 那一组。锁序在 `disk` 之前。
    op_lock: tokio::sync::Mutex<()>,
}

impl Engine {
    /// 从配置创建引擎，初始化规则状态表（全部为 Stopped）。
    ///
    /// 这样构造的引擎不关联配置文件，规则改动不会落盘。要持久化请用
    /// [`Engine::with_config_path`]。
    pub fn new(config: Config) -> Self {
        Self::build(config, None)
    }

    /// 从配置创建引擎，并记住它来自哪个文件，使规则改动能写回磁盘。
    pub fn with_config_path(config: Config, path: impl Into<PathBuf>) -> Self {
        Self::build(config, Some(path.into()))
    }

    fn build(config: Config, config_path: Option<PathBuf>) -> Self {
        let disk = config_path.as_ref().and_then(|p| std::fs::read(p).ok());
        let mut states = HashMap::new();
        for rule in &config.rules {
            states.insert(rule.id.clone(), RuleState::new());
        }
        Self {
            config: Arc::new(RwLock::new(config)),
            states: Arc::new(RwLock::new(states)),
            config_path: RwLock::new(config_path),
            disk: Mutex::new(disk),
            op_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 读取当前配置的快照。
    pub fn config(&self) -> Config {
        self.config.read().clone()
    }

    /// 查询单条规则的运行状态（不存在时返回 None）。
    pub fn rule_status(&self, id: &str) -> Option<RuleStatus> {
        self.states.read().get(id).map(|s| s.status.clone())
    }

    /// 查询所有规则的状态快照：`(id, status, stats_snapshot)`。
    pub fn all_statuses(&self) -> Vec<(String, RuleStatus, crate::status::StatsSnapshot)> {
        self.states
            .read()
            .iter()
            .map(|(id, s)| (id.clone(), s.status.clone(), s.stats.snapshot()))
            .collect()
    }

    /// 启动单条规则。若规则已在运行则返回 `Error::AlreadyRunning`。
    pub async fn start_rule(&self, id: &str) -> Result<()> {
        let _op = self.op_lock.lock().await;
        self.start_locked(id).await
    }

    async fn start_locked(&self, id: &str) -> Result<()> {
        let rule = {
            let cfg = self.config.read();
            cfg.rule(id)
                .ok_or_else(|| Error::UnknownRule(id.to_owned()))?
                .clone()
        };

        // 检查并设置为 Starting，记下这次启动的代数。
        let generation = {
            let mut states = self.states.write();
            let state = states
                .entry(id.to_owned())
                .or_insert_with(RuleState::new);
            if state.status == RuleStatus::Running || state.status == RuleStatus::Starting {
                return Err(Error::AlreadyRunning { id: id.to_owned() });
            }
            state.status = RuleStatus::Starting;
            state.generation += 1;
            state.generation
        };

        // 先绑定端口。端口被占用、证书读不出来这类错误必须当场返回给调用方，
        // 否则 CLI 会报"已启动"，GUI 会亮绿灯，真相只留在日志里。
        let bound = match listener::bind(&rule).await {
            Ok(b) => b,
            Err(e) => {
                let reason = e.localized();
                log_rule_failed(id, &reason);
                if let Some(state) = self.states.write().get_mut(id) {
                    state.status = RuleStatus::Failed(reason);
                }
                return Err(e);
            }
        };

        // 端口写 0 时由系统分配，日志里要说实际的那个。在这里记而不是在监听任务里：
        // 那样它会落在调用方「已启动」之类的日志后面。
        let addr = bound
            .local_addr()
            .map_or_else(|_| rule.listen.clone(), |a| a.to_string());
        tracing::info!(
            rule_id = %id,
            "{}",
            crate::i18n::tr_args(
                "log.rule_listening",
                &[("addr", &addr), ("detail", &rule.detail_str())]
            )
        );

        // 状态先写成 Running 再 spawn：反过来的话，任务可能抢先结束并写入
        // Stopped/Failed，随后被这里的赋值覆盖回 Running。
        let cancel = CancellationToken::new();
        let stats = {
            let mut states = self.states.write();
            match states.get_mut(id).filter(|s| s.generation == generation) {
                Some(state) => {
                    state.status = RuleStatus::Running;
                    state.cancel = Some(cancel.clone());
                    Arc::clone(&state.stats)
                }
                // 持着 op_lock，状态条目不会在绑定期间被别人动过。
                None => return Err(Error::UnknownRule(id.to_owned())),
            }
        };

        let states = Arc::clone(&self.states);
        let rule_id = id.to_owned();
        let handle = tokio::spawn(async move {
            let result = listener::serve(bound, rule, stats, cancel).await;
            if let Err(e) = &result {
                log_rule_failed(&rule_id, &e.localized());
            }

            let mut states = states.write();
            if let Some(state) = states
                .get_mut(&rule_id)
                .filter(|s| s.generation == generation)
            {
                state.status = match result {
                    Ok(()) => RuleStatus::Stopped,
                    Err(e) => RuleStatus::Failed(e.localized()),
                };
                state.cancel = None;
                state.handle = None;
            }
        });

        // 任务若已经跑完（启动后立刻被取消），状态已不是 Running，句柄无需保留。
        {
            let mut states = self.states.write();
            if let Some(state) = states.get_mut(id) {
                if state.generation == generation && state.status == RuleStatus::Running {
                    state.handle = Some(handle);
                }
            }
        }

        Ok(())
    }

    /// 停止单条规则，等待其任务退出（最多 5 秒）。上次启动失败留下的状态也一并清掉。
    pub async fn stop_rule(&self, id: &str) -> Result<()> {
        let _op = self.op_lock.lock().await;
        if self.rule_status(id).is_none() {
            return Err(Error::UnknownRule(id.to_owned()));
        }
        self.stop_locked(&[id]).await;
        Ok(())
    }

    /// 停止一批规则：先全部叫停，再一起等，免得一条条地等。
    async fn stop_locked(&self, ids: &[&str]) {
        let mut handles = Vec::new();
        {
            let mut states = self.states.write();
            for id in ids {
                let Some(state) = states.get_mut(*id) else {
                    continue;
                };
                // 状态当场改好，而不是等监听任务退出时再回写：下面最多只等 5 秒，
                // 等不到的话任务会在稍后某个时刻收尾，那时规则也许已被重新启动了。
                state.generation += 1;
                state.status = RuleStatus::Stopped;
                if let Some(token) = state.cancel.take() {
                    token.cancel();
                }
                handles.extend(state.handle.take());
            }
        }
        let _ = tokio::time::timeout(STOP_TIMEOUT, async {
            for handle in handles {
                let _ = handle.await;
            }
        })
        .await;
    }

    /// 启动配置中全部已启用的规则，返回没能启动的。本来就在运行的不算失败。
    pub async fn start_all(&self) -> Vec<(String, Error)> {
        let _op = self.op_lock.lock().await;
        let ids: Vec<String> = self
            .config
            .read()
            .enabled_rules()
            .iter()
            .map(|r| r.id.clone())
            .collect();

        let mut errors = Vec::new();
        for id in ids {
            match self.start_locked(&id).await {
                Ok(()) | Err(Error::AlreadyRunning { .. }) => {}
                Err(e) => errors.push((id, e)),
            }
        }
        errors
    }

    /// 停止全部规则。
    pub async fn stop_all(&self) {
        let _op = self.op_lock.lock().await;
        let ids: Vec<String> = self.states.read().keys().cloned().collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        self.stop_locked(&ids).await;
    }

    /// 仍开着的连接数，含规则停止后还在收尾的。
    pub fn active_connections(&self) -> u64 {
        self.states
            .read()
            .values()
            .map(|s| s.stats.snapshot().active.max(0) as u64)
            .sum()
    }

    /// 等仍在传输的连接收尾，最多等 `limit`。退出进程之前、[`Self::stop_all`] 之后调用，
    /// 否则正在流式返回的响应会随进程一起断掉。
    pub async fn drain(&self, limit: Duration) {
        let _ = tokio::time::timeout(limit, async {
            while self.active_connections() > 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    }

    /// 换用另一个配置文件：`config` 是 `path` 里的内容，此后的改动都写到 `path`。
    ///
    /// 新配置里定义一字未改的规则照常运行——只是挪了个位置的配置不必打断正在跑的
    /// 规则；其余在跑的（被删掉的、同一个 ID 定义已经不同的）先停掉：同一个 ID 在
    /// 两个文件里可能是完全不同的两条规则，不能拿旧的定义接着跑。新文件的应用设置
    /// （语言、日志）即时生效。不写盘：`path` 里本来就是这份内容。
    pub async fn switch_config(&self, config: Config, path: PathBuf) {
        let _op = self.op_lock.lock().await;
        let changed: Vec<String> = self
            .config
            .read()
            .rules
            .iter()
            .filter(|old| config.rule(&old.id) != Some(*old))
            .map(|r| r.id.clone())
            .collect();

        let changed: Vec<&str> = changed.iter().map(String::as_str).collect();
        self.stop_locked(&changed).await;
        config.app.apply();

        // 拿着这把锁换：别让一次正在进行的保存把旧配置写进新文件。
        let mut disk = self.disk.lock();
        *disk = std::fs::read(&path).ok();
        *self.config_path.write() = Some(path);
        self.replace_config(config);
    }

    /// 换上新配置，状态表随之对齐：摘掉已不存在的规则，给新来的补条目。
    /// 调用方负责先停掉要摘掉的规则。
    fn replace_config(&self, config: Config) {
        let mut states = self.states.write();
        states.retain(|id, _| config.rule(id).is_some());
        for rule in &config.rules {
            states.entry(rule.id.clone()).or_insert_with(RuleState::new);
        }
        *self.config.write() = config;
    }

    /// 配置文件路径。`None` 表示这份配置不来自磁盘，改动不会落盘。
    pub fn config_path(&self) -> Option<PathBuf> {
        self.config_path.read().clone()
    }

    /// 正在运行的规则数，供托盘图标状态与悬停提示使用。
    pub fn running_count(&self) -> usize {
        self.states
            .read()
            .values()
            .filter(|s| s.status == RuleStatus::Running)
            .count()
    }

    /// 改配置的唯一途径：在副本上改，写盘成功之后才换上内存里的那份。
    ///
    /// 反过来（先改内存再写盘）的话，写盘失败会留下界面上看得见、文件里却没有的改动，
    /// 重启就没了。
    fn commit(&self, edit: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
        let mut disk = self.disk.lock();
        let mut draft = self.config.read().clone();
        edit(&mut draft)?;
        self.save(&mut disk, &draft)?;
        *self.config.write() = draft;
        Ok(())
    }

    /// 写盘。未关联配置文件时静默成功；`disk` 是持锁拿到的上次文件内容。
    ///
    /// 文件若在外面被改过就拒绝：照写的话，用户手工加的规则会悄无声息地消失。
    fn save(&self, disk: &mut Option<Vec<u8>>, config: &Config) -> Result<()> {
        let Some(path) = self.config_path() else {
            return Ok(());
        };
        let content = config.to_file_content()?.into_bytes();
        if let Ok(current) = std::fs::read(&path) {
            if disk.as_ref() != Some(&current) && current != content {
                return Err(Error::ConfigChangedOnDisk(path));
            }
        }
        config.save(&path)?;
        *disk = Some(content);
        Ok(())
    }

    /// 新增规则，或按 ID 覆盖已有规则，并落盘。
    ///
    /// 返回 `Err` 表示没有存下，配置与运行状态都原样未动；`Ok(Some(e))` 表示已经存下，
    /// 但随后启动失败。
    ///
    /// 存下之后让运行状态跟上：
    /// - 新启用的（含新建时就勾了启用）启动，刚停用的停止；
    /// - 正在运行的换成新定义重启，手动启动、并未启用的也一样；只改了名称的不重启；
    /// - 上次启动失败的，若仍启用就用新定义再试；
    /// - 启用着却被手动停下的，保持停止。
    pub async fn upsert_rule(&self, rule: Rule) -> Result<Option<Error>> {
        let _op = self.op_lock.lock().await;
        let id = rule.id.clone();
        let new = rule.clone();
        let old = self.config.read().rule(&id).cloned();

        self.commit(|draft| {
            draft.put_rule(rule);
            draft.validate_rule(&id)
        })?;
        let status = self
            .states
            .write()
            .entry(id.clone())
            .or_insert_with(RuleState::new)
            .status
            .clone();

        let was_enabled = old.as_ref().is_some_and(|r| r.enabled);
        let start = match status {
            RuleStatus::Running | RuleStatus::Starting => {
                let disabled_now = was_enabled && !new.enabled;
                if !disabled_now && old.is_some_and(|r| r.same_service(&new)) {
                    return Ok(None);
                }
                !disabled_now
            }
            RuleStatus::Failed(_) => new.enabled,
            RuleStatus::Stopped => new.enabled && !was_enabled,
        };
        self.stop_locked(&[&id]).await;
        if start {
            return Ok(self.start_locked(&id).await.err());
        }
        Ok(None)
    }

    /// 删除规则：从配置里摘除并落盘，然后停止。没能落盘时规则原样保留、继续运行。
    pub async fn remove_rule(&self, id: &str) -> Result<()> {
        let _op = self.op_lock.lock().await;
        self.commit(|draft| {
            if draft.rule(id).is_none() {
                return Err(Error::UnknownRule(id.to_owned()));
            }
            draft.rules.retain(|r| r.id != id);
            Ok(())
        })?;
        self.stop_locked(&[id]).await;
        self.states.write().remove(id);
        Ok(())
    }

    /// 切换规则的启用开关：置为启用则启动，置为停用则停止，两者都落盘。
    /// 保存失败时保持原有开关与运行状态；启动失败则保留启用配置，并报告 Failed。
    pub async fn set_rule_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let _op = self.op_lock.lock().await;
        self.commit(|draft| {
            draft
                .rule_mut(id)
                .ok_or_else(|| Error::UnknownRule(id.to_owned()))?
                .enabled = enabled;
            Ok(())
        })?;

        if !enabled {
            self.stop_locked(&[id]).await;
            return Ok(());
        }
        // 已在运行时会返回 AlreadyRunning，这不算切换失败。
        match self.start_locked(id).await {
            Err(Error::AlreadyRunning { .. }) => Ok(()),
            other => other,
        }
    }

    /// 替换全局应用设置，把语言、日志开关与级别即时应用到本进程，随后落盘。
    ///
    /// 副作用先于写盘生效：即便写盘失败，界面语言与日志行为也已跟上用户的选择，
    /// 调用方拿到的错误只关乎持久化。
    pub fn update_app_config(&self, app: AppConfig) -> Result<()> {
        app.apply();
        let mut disk = self.disk.lock();
        self.config.write().app = app;
        let config = self.config();
        self.save(&mut disk, &config)
    }
}

/// 启动失败一律在这里记日志，不指望调用方：界面的提示条一次只显示一条，且转眼就没。
fn log_rule_failed(id: &str, reason: &str) {
    tracing::error!(
        rule_id = %id,
        "{}",
        crate::i18n::tr_args("log.rule_failed", &[("reason", reason)])
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AuthConfig, Mode, Upstream};

    /// 用 [`Engine::new`] 构造的引擎 `config_path` 为 `None`，保存静默成功，
    /// 所以下面这些用例不碰磁盘，也不需要临时目录。
    fn engine() -> Engine {
        Engine::new(Config::default_empty())
    }

    fn rule(id: &str, port: u16) -> Rule {
        Rule {
            id: id.to_owned(),
            name: String::new(),
            enabled: false,
            mode: Mode::Reverse,
            listen: format!("127.0.0.1:{port}"),
            target: Some("https://api.anthropic.com".to_owned()),
            upstream: Upstream::default(),
            tls: None,
            auth: AuthConfig::default(),
        }
    }

    // ── upsert_rule ────────────────────────────────────────

    #[tokio::test]
    async fn upsert_adds_rule_and_state_entry() {
        let e = engine();
        e.upsert_rule(rule("a", 9300)).await.unwrap();

        assert_eq!(e.config().rules.len(), 1);
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Stopped));
    }

    #[tokio::test]
    async fn upsert_same_id_replaces_instead_of_appending() {
        let e = engine();
        e.upsert_rule(rule("a", 9301)).await.unwrap();

        let mut changed = rule("a", 9302);
        changed.name = "renamed".to_owned();
        e.upsert_rule(changed).await.unwrap();

        let cfg = e.config();
        assert_eq!(cfg.rules.len(), 1);
        assert_eq!(cfg.rules[0].listen, "127.0.0.1:9302");
        assert_eq!(cfg.rules[0].name, "renamed");
    }

    /// 校验在配置副本上做，被拒的规则不能留下痕迹。
    #[tokio::test]
    async fn upsert_invalid_rule_leaves_config_untouched() {
        let e = engine();
        e.upsert_rule(rule("a", 9310)).await.unwrap();

        let mut bad = rule("b", 9311);
        bad.target = None; // 反向模式缺 target
        assert!(e.upsert_rule(bad).await.is_err());

        let cfg = e.config();
        assert_eq!(cfg.rules.len(), 1);
        assert_eq!(cfg.rules[0].id, "a");
        assert_eq!(e.rule_status("b"), None);
    }

    /// 端口冲突是跨规则约束：只校验新来的这一条查不出来。
    #[tokio::test]
    async fn upsert_listen_conflict_rejected() {
        let e = engine();
        e.upsert_rule(rule("a", 9320)).await.unwrap();
        assert!(matches!(
            e.upsert_rule(rule("b", 9320)).await,
            Err(Error::ListenConflict { .. })
        ));
        assert_eq!(e.config().rules.len(), 1);
    }

    // ── remove_rule ────────────────────────────────────────

    #[tokio::test]
    async fn remove_drops_rule_and_state() {
        let e = engine();
        e.upsert_rule(rule("a", 9330)).await.unwrap();
        e.remove_rule("a").await.unwrap();

        assert!(e.config().rules.is_empty());
        assert_eq!(e.rule_status("a"), None);
    }

    #[tokio::test]
    async fn remove_unknown_rule_reports_unknown() {
        let e = engine();
        assert!(matches!(
            e.remove_rule("ghost").await,
            Err(Error::UnknownRule(id)) if id == "ghost"
        ));
    }

    // ── set_rule_enabled ───────────────────────────────────

    #[tokio::test]
    async fn disabling_rule_writes_flag() {
        let e = engine();
        e.upsert_rule(rule("a", 9340)).await.unwrap();
        e.set_rule_enabled("a", false).await.unwrap();

        assert!(!e.config().rules[0].enabled);
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Stopped));
    }

    /// 启用会真的去绑端口，成功后状态转 Running；再启用一次不算失败
    /// （`AlreadyRunning` 被当作切换成功）。
    #[tokio::test]
    async fn enabling_rule_starts_and_is_idempotent() {
        let e = engine();
        let mut r = rule("a", 0); // 端口 0：由系统分配，不会撞上别的测试
        r.enabled = false;
        e.upsert_rule(r).await.unwrap();

        e.set_rule_enabled("a", true).await.unwrap();
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));

        e.set_rule_enabled("a", true).await.unwrap();
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));

        e.set_rule_enabled("a", false).await.unwrap();
        assert_eq!(e.running_count(), 0);
    }

    /// 同一轮轮询中先关闭再开启：关闭会等待旧监听退出，后续开启必须等端口释放。
    /// 若只依靠 generation，开启会撞上自己的旧监听，最终留下 enabled=true/Failed。
    #[tokio::test]
    async fn disabling_then_enabling_concurrently_keeps_latest_rule_running() {
        let e = engine();
        let r = rule("a", free_port());
        let address = r.listen.clone();
        e.upsert_rule(r).await.unwrap();
        e.start_rule("a").await.unwrap();

        let (disabled, enabled) = tokio::join!(
            biased;
            e.set_rule_enabled("a", false),
            e.set_rule_enabled("a", true),
        );
        disabled.unwrap();
        enabled.unwrap();
        assert!(e.config().rule("a").unwrap().enabled);
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));
        assert!(tokio::net::TcpStream::connect(&address).await.is_ok());

        e.stop_all().await;
        assert!(std::net::TcpListener::bind(&address).is_ok());
    }

    /// 外部程序占用端口仍然是可见的启动错误，释放后再次启用可以恢复。
    #[tokio::test]
    async fn enabling_rule_reports_bind_failure_and_can_retry() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = occupied.local_addr().unwrap().port();
        let e = engine();
        let mut r = rule("a", port);
        r.enabled = false;
        e.upsert_rule(r).await.unwrap();

        assert!(matches!(
            e.set_rule_enabled("a", true).await,
            Err(Error::Bind { .. })
        ));
        assert!(e.config().rule("a").unwrap().enabled);
        assert!(matches!(e.rule_status("a"), Some(RuleStatus::Failed(_))));

        drop(occupied);
        e.set_rule_enabled("a", true).await.unwrap();
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));
        e.stop_all().await;
    }

    #[tokio::test]
    async fn set_enabled_unknown_rule_reports_unknown() {
        let e = engine();
        assert!(matches!(
            e.set_rule_enabled("ghost", true).await,
            Err(Error::UnknownRule(_))
        ));
    }

    /// 把配置文件的父路径设为普通文件，可靠模拟写盘失败，不依赖平台权限语义。
    fn unwritable_config_path() -> (PathBuf, PathBuf) {
        let blocker = std::env::temp_dir().join(format!(
            "aoproxy_enabled_save_failure_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&blocker, b"not a directory").unwrap();
        let path = blocker.join("config.toml");
        (blocker, path)
    }

    #[tokio::test]
    async fn disabling_rule_when_save_fails_preserves_enabled_running_rule() {
        let (blocker, path) = unwritable_config_path();
        let mut r = rule("a", free_port());
        r.enabled = true;
        let address = r.listen.clone();
        let mut config = Config::default_empty();
        config.rules.push(r);
        let e = Engine::with_config_path(config, path);
        e.start_rule("a").await.unwrap();

        assert!(matches!(
            e.set_rule_enabled("a", false).await,
            Err(Error::ConfigWrite { .. })
        ));
        assert!(e.config().rule("a").unwrap().enabled);
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));
        assert!(tokio::net::TcpStream::connect(&address).await.is_ok());

        e.stop_all().await;
        std::fs::remove_file(blocker).unwrap();
    }

    #[tokio::test]
    async fn enabling_rule_when_save_fails_preserves_disabled_stopped_rule() {
        let (blocker, path) = unwritable_config_path();
        let mut r = rule("a", free_port());
        r.enabled = false;
        let address = r.listen.clone();
        let mut config = Config::default_empty();
        config.rules.push(r);
        let e = Engine::with_config_path(config, path);

        assert!(matches!(
            e.set_rule_enabled("a", true).await,
            Err(Error::ConfigWrite { .. })
        ));
        assert!(!e.config().rule("a").unwrap().enabled);
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Stopped));
        assert!(std::net::TcpListener::bind(&address).is_ok());

        std::fs::remove_file(blocker).unwrap();
    }

    /// 保存失败时，编辑与删除都不得留下痕迹：旧规则还在配置里，也还在跑。
    #[tokio::test]
    async fn failed_save_leaves_running_rule_alone() {
        let (blocker, path) = unwritable_config_path();
        let r = rule("a", free_port());
        let mut config = Config::default_empty();
        config.rules.push(r.clone());
        let e = Engine::with_config_path(config, path);
        e.start_rule("a").await.unwrap();

        assert!(e.upsert_rule(rule("a", free_port())).await.is_err());
        assert!(e.remove_rule("a").await.is_err());
        assert_eq!(e.config().rule("a"), Some(&r));
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));
        assert!(tokio::net::TcpStream::connect(&r.listen).await.is_ok());

        e.stop_all().await;
        std::fs::remove_file(blocker).unwrap();
    }

    /// 文件在外面被改过就不覆盖；重新载入之后恢复正常。
    #[tokio::test]
    async fn external_edit_is_not_overwritten() {
        let path = std::env::temp_dir().join(format!(
            "aoproxy_external_{}_{}.toml",
            std::process::id(),
            free_port()
        ));
        let mut config = Config::default_empty();
        config.rules.push(rule("a", 9370));
        config.save(&path).unwrap();
        let e = Engine::with_config_path(config.clone(), &path);
        e.set_rule_enabled("a", false).await.unwrap(); // 自己写的不算外部改动
        e.set_rule_enabled("a", false).await.unwrap();

        config.rules.push(rule("by_hand", 9371));
        config.save(&path).unwrap();
        assert!(matches!(
            e.upsert_rule(rule("b", 9372)).await,
            Err(Error::ConfigChangedOnDisk(_))
        ));
        assert!(e.config().rule("b").is_none());
        assert!(Config::load(&path).unwrap().rule("by_hand").is_some());

        e.switch_config(Config::load(&path).unwrap(), path.clone()).await;
        e.upsert_rule(rule("b", 9372)).await.unwrap();
        assert_eq!(Config::load(&path).unwrap().rules.len(), 3);
        let _ = std::fs::remove_file(&path);
    }

    // ── 编辑规则后的运行状态 ─────────────────────────────────

    #[tokio::test]
    async fn saving_an_enabled_rule_starts_it() {
        let e = engine();
        let mut r = rule("a", free_port());
        r.enabled = true;
        assert!(e.upsert_rule(r.clone()).await.unwrap().is_none());
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));

        // 手动停下之后再编辑，不替用户重新启动。
        e.stop_rule("a").await.unwrap();
        r.listen = format!("127.0.0.1:{}", free_port());
        e.upsert_rule(r.clone()).await.unwrap();
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Stopped));

        e.start_rule("a").await.unwrap();
        r.enabled = false;
        e.upsert_rule(r).await.unwrap();
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Stopped));
    }

    /// 手动启动、并未启用的规则，改了定义就重启，不能一改就停在那里；
    /// 只改名称连重启都不必。
    #[tokio::test]
    async fn editing_a_manually_started_rule_keeps_it_running() {
        let e = engine();
        let mut r = rule("a", free_port());
        e.upsert_rule(r.clone()).await.unwrap();
        e.start_rule("a").await.unwrap();
        let generation = || e.states.read()["a"].generation;
        let before = generation();

        r.name = "renamed".to_owned();
        e.upsert_rule(r.clone()).await.unwrap();
        assert_eq!(generation(), before, "只改名称不该重启");

        r.listen = format!("127.0.0.1:{}", free_port());
        e.upsert_rule(r.clone()).await.unwrap();
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));
        assert!(tokio::net::TcpStream::connect(&r.listen).await.is_ok());
        e.stop_all().await;
    }

    /// 端口被占导致启动失败，换个端口保存即可恢复；停止或停用则清掉失败状态。
    #[tokio::test]
    async fn failed_status_does_not_stick() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut r = rule("a", occupied.local_addr().unwrap().port());
        r.enabled = true;
        let e = engine();
        assert!(matches!(
            e.upsert_rule(r.clone()).await,
            Ok(Some(Error::Bind { .. }))
        ));
        assert!(matches!(e.rule_status("a"), Some(RuleStatus::Failed(_))));
        e.stop_all().await;
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Stopped));

        assert_eq!(e.start_all().await.len(), 1);
        r.listen = format!("127.0.0.1:{}", free_port());
        assert!(e.upsert_rule(r).await.unwrap().is_none());
        assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));

        // 已在运行的不算启动失败。
        assert!(e.start_all().await.is_empty());
        e.stop_all().await;
    }

    /// 界面上连点「停止」「启动」：后一个要等前一个释放端口。
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_stop_and_start_do_not_collide() {
        let e = Arc::new(engine());
        e.upsert_rule(rule("a", free_port())).await.unwrap();
        for _ in 0..50 {
            let _ = e.start_rule("a").await;
            let (stop, start) = (Arc::clone(&e), Arc::clone(&e));
            let stop = tokio::spawn(async move { stop.stop_rule("a").await });
            let start = tokio::spawn(async move { start.start_rule("a").await });
            stop.await.unwrap().unwrap();
            let started = start.await.unwrap();
            assert!(
                matches!(started, Ok(()) | Err(Error::AlreadyRunning { .. })),
                "{started:?}"
            );
        }
        e.stop_all().await;
    }

    // ── 启停 ───────────────────────────────────────────────

    /// 系统分配一个此刻空闲的端口。拿到后立即释放，留给规则去绑。
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("分配空闲端口")
            .port()
    }

    /// 停下之后立刻再启动：旧监听任务的收尾不能把新实例的状态改掉。
    #[tokio::test]
    async fn restart_right_after_stop() {
        let e = engine();
        e.upsert_rule(rule("a", free_port())).await.unwrap();
        for _ in 0..20 {
            e.start_rule("a").await.unwrap();
            assert_eq!(e.rule_status("a"), Some(RuleStatus::Running));
            e.stop_rule("a").await.unwrap();
            assert_eq!(e.rule_status("a"), Some(RuleStatus::Stopped));
        }
        assert_eq!(e.running_count(), 0);
    }

    // ── switch_config ──────────────────────────────────────

    /// 换配置文件：定义一字未改的规则照常运行，改过的停掉，没了的连状态一起摘掉，
    /// 此后的改动写进新文件。
    #[tokio::test]
    async fn switch_config_keeps_only_identical_rules_running() {
        let e = engine();
        let same = rule("same", free_port());
        let changed = rule("changed", free_port());
        let gone = rule("gone", free_port());
        for r in [&same, &changed, &gone] {
            e.upsert_rule(r.clone()).await.unwrap();
            e.start_rule(&r.id).await.unwrap();
        }

        let mut next = Config::default_empty();
        next.rules.push(same.clone());
        next.rules.push(Rule {
            name: "renamed".to_owned(),
            ..changed.clone()
        });
        next.rules.push(rule("new", 9360));

        let path = std::env::temp_dir().join(format!(
            "aoproxy_switch_{}_{}.toml",
            std::process::id(),
            free_port()
        ));
        e.switch_config(next, path.clone()).await;

        assert_eq!(e.rule_status("same"), Some(RuleStatus::Running));
        assert_eq!(e.rule_status("changed"), Some(RuleStatus::Stopped));
        assert_eq!(e.rule_status("gone"), None);
        assert_eq!(e.rule_status("new"), Some(RuleStatus::Stopped));
        assert_eq!(e.config_path(), Some(path.clone()));

        e.set_rule_enabled("new", false).await.unwrap();
        let saved = Config::load(&path).expect("改动应写进新文件");
        assert!(!saved.rule("new").unwrap().enabled);

        e.stop_all().await;
        let _ = std::fs::remove_file(&path);
    }
}
