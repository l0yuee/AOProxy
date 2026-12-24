//! 主桥接对象 `AppBridge`。
//!
//! 经 [`shared`] 取引擎，向 QML 暴露：
//! - `configPath` 属性与 `applyConfigPath(path)`：查看、更换配置文件
//! - `setRuleEnabled(id, on)` 等规则操作
//! - `autostartEnabled()` / `setAutostart(on)`：开机自启
//! - `statusChanged()` 信号，规则状态变化时触发

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cxx_qt_lib::{QString, QUrl};

use aoproxy_core::config::{ConfigFile, Shell};
use aoproxy_core::{
    autostart, config, i18n, AppConfig, Engine, Error, Language, LogLevel, RuleStatus,
    Switched,
};

use super::rule_model::status_tag;
use super::shared;

// ─────────────────────── Rust 状态 ───────────────────────

/// AppBridge 的 Rust 侧字段（cxx-qt 要求 Data struct 实现 Default）。
///
/// 这里不存引擎：启动时配置读不出来就没有引擎，要等设置页换上一个能读的配置文件
/// 才建起来，所以每次用都去 [`shared::engine`] 取。
pub struct AppBridgeState {
    /// 当前使用的配置文件。类型必须与 `#[qproperty(QString, config_path)]` 声明一致。
    config_path: QString,
    /// 平台默认的配置文件位置，设置页「改回默认位置」用。
    default_config_path: QString,
    /// 运行中的规则数，驱动托盘图标两态与悬停提示。
    running_count: i32,
    /// 最近一次操作的错误文案，空串表示无错误。
    last_error: QString,
    /// 配置文件没能读出来的原因，空串表示读出来了。与 `last_error` 分开：它不是哪次
    /// 操作的结果，不能被之后某次操作成功清掉，要一直留到换上能用的配置文件。
    config_error: QString,
    /// 配置读出来了、内容却有问题（两条规则撞了端口之类），空串表示没有。照常载入好让
    /// 用户去改；同样不是哪次操作的结果，改好了自然消失。
    config_warning: QString,
    /// 最近一次没存下是因为配置文件在别处被改过。界面据此给出「重新载入」。
    config_stale: bool,
    /// 托盘是否可用。Linux 上检测不到 StatusNotifier 时为 false，
    /// 关闭窗口改为退出，避免程序藏进不存在的托盘里找不回来。
    tray_available: bool,
    /// 当前语言标签，仅用于让 QML 的 `tr()` 绑定在语言切换后失效重算。
    language: QString,
    /// 程序版本，取自 `aoproxy_core::VERSION`（即 Cargo.toml 里的版本号）。
    /// 走属性而不是让 QML 写死：版本号只该有一处来源，
    /// 界面上的和 `aoproxy --version` 报的必须是同一个。
    version: QString,
    /// 本平台能否开机自启，不能时设置页的开关置灰。
    autostart_supported: bool,
    /// 这次是开机自启拉起来的：界面缩在托盘里。
    launched_at_login: bool,
    /// 日志开关与级别的属性镜像。托盘菜单和设置页都能改这两项，
    /// 做成带变更信号的属性，一边改了另一边的勾选状态跟着变。
    logging_enabled: bool,
    log_level: QString,
    /// 推测出的系统语言标签，设置页「跟随系统」那一项括号里显示它。
    system_language: QString,
}

impl Default for AppBridgeState {
    fn default() -> Self {
        // 引擎与启动信息在 main 中初始化一次，
        // 确保与 RuleModel / LogModel 看到的是同一个实例。
        let launch = shared::launch();
        Self {
            config_path: launch.map(|l| path_qstring(&l.config_path)).unwrap_or_default(),
            default_config_path: launch
                .map(|l| path_qstring(&l.default_config_path))
                .unwrap_or_default(),
            running_count: shared::engine().map_or(0, |e| e.running_count() as i32),
            last_error: QString::default(),
            config_error: QString::from(
                launch
                    .and_then(|l| l.config_error.as_deref())
                    .unwrap_or_default(),
            ),
            config_warning: config_warning(),
            config_stale: false,
            tray_available: super::tray_available(),
            language: QString::from(i18n::language().tag()),
            version: QString::from(aoproxy_core::VERSION),
            autostart_supported: autostart::is_supported(),
            launched_at_login: launch.is_some_and(|l| l.launched_at_login),
            logging_enabled: current_app().logging_enabled,
            log_level: QString::from(current_app().log_level.to_string().as_str()),
            system_language: QString::from(Language::detect().tag()),
        }
    }
}

// ─────────────────────── cxx-qt 桥接 ───────────────────────

#[cxx_qt::bridge]
pub mod qobject {
    unsafe extern "C++" {
        include!("cxx-qt-lib/qstring.h");
        type QString = cxx_qt_lib::QString;
        include!("cxx-qt-lib/qurl.h");
        type QUrl = cxx_qt_lib::QUrl;
    }

    unsafe extern "RustQt" {
        /// 主控制桥接对象，在 QML 中以 `AppBridge` 类型注册。
        ///
        /// cxx-qt 默认按 Rust 函数名生成 Qt 侧名字，不会转驼峰。QML 习惯用
        /// 驼峰（信号 `status_changed` 的处理器会变成 `onStatus_changed`），
        /// 所以这里统一用 `cxx_name` 指定 Qt 侧名称。
        #[qobject]
        #[qml_element]
        #[qproperty(QString, config_path, cxx_name = "configPath")]
        #[qproperty(QString, default_config_path, cxx_name = "defaultConfigPath")]
        #[qproperty(i32, running_count, cxx_name = "runningCount")]
        #[qproperty(QString, last_error, cxx_name = "lastError")]
        #[qproperty(QString, config_error, cxx_name = "configError")]
        #[qproperty(QString, config_warning, cxx_name = "configWarning")]
        #[qproperty(bool, config_stale, cxx_name = "configStale")]
        #[qproperty(bool, tray_available, cxx_name = "trayAvailable")]
        /// 当前语言标签。QML 的 `tr()` 是函数而非属性，绑定不会自动重算；
        /// 让辅助函数在调用 `tr()` 前先读一次这个属性，语言一变绑定即失效重算。
        ///
        /// 属性自带的 `languageChanged` 通知信号就是 QML 侧接的那个，
        /// 不要再手写一个同名 `#[qsignal]`——cxx 会报重复定义。
        #[qproperty(QString, language)]
        /// 程序版本号，只读。窗口标题、顶栏徽标与设置页的「关于」行都读它。
        #[qproperty(QString, version)]
        #[qproperty(bool, autostart_supported, cxx_name = "autostartSupported")]
        #[qproperty(bool, launched_at_login, cxx_name = "launchedAtLogin")]
        /// 日志是否开启、日志级别（`error` … `trace`），只读镜像：
        /// 改用 `enableLogging` / `selectLogLevel`，直接赋值不会落盘。
        #[qproperty(bool, logging_enabled, cxx_name = "loggingEnabled")]
        #[qproperty(QString, log_level, cxx_name = "logLevel")]
        /// 推测出的系统语言（`zh-CN` 或 `en-US`），只读。
        #[qproperty(QString, system_language, cxx_name = "systemLanguage")]
        type AppBridge = super::AppBridgeState;

        /// 规则状态发生变化（启动/停止/失败）时发出，QML 监听后刷新列表。
        /// QML 侧对应 `onStatusChanged`。
        #[qsignal]
        #[cxx_name = "statusChanged"]
        fn status_changed(self: Pin<&mut AppBridge>);

        /// 换了配置文件，规则与应用设置都已是新文件里的。设置页据此重读各项。
        #[qsignal]
        #[cxx_name = "configChanged"]
        fn config_changed(self: Pin<&mut AppBridge>);

        /// `saveRule` 有了结果。`error` 为空表示已存下，对话框据此关闭；否则是没存下的
        /// 原因。存下之后启动失败不算在内，那会显示在规则卡片与 `lastError` 上。
        #[qsignal]
        #[cxx_name = "ruleSaved"]
        fn rule_saved(self: Pin<&mut AppBridge>, error: QString);

        /// 打开或关掉一条规则：随即启动或停止，并记进配置文件，下次打开程序时照旧。
        /// 对没启动成的规则再打开一次，就是重试。
        #[qinvokable]
        #[cxx_name = "setRuleEnabled"]
        fn set_rule_enabled(self: Pin<&mut AppBridge>, id: &QString, enabled: bool);

        /// 打开全部规则。
        #[qinvokable]
        #[cxx_name = "startAll"]
        fn start_all(self: Pin<&mut AppBridge>);

        /// 关掉全部规则。
        #[qinvokable]
        #[cxx_name = "stopAll"]
        fn stop_all(self: Pin<&mut AppBridge>);

        /// 程序打开时启动上次开着的规则，不动任何开关。
        #[qinvokable]
        #[cxx_name = "startEnabled"]
        fn start_enabled(self: Pin<&mut AppBridge>);

        /// 这条规则能跑、但多半不是本意的地方，JSON 字符串数组。编辑对话框边填边显示。
        #[qinvokable]
        #[cxx_name = "ruleWarnings"]
        fn rule_warnings(self: &AppBridge, json: &QString) -> QString;

        /// 新增规则（`is_new`，ID 不得与已有的重复）或按 ID 覆盖已有规则。`json` 为编辑
        /// 对话框序列化出的规则对象；校验与保存的结果都经 `ruleSaved` 反馈。
        #[qinvokable]
        #[cxx_name = "saveRule"]
        fn save_rule(self: Pin<&mut AppBridge>, json: &QString, is_new: bool);

        /// 删除规则。
        #[qinvokable]
        #[cxx_name = "deleteRule"]
        fn delete_rule(self: Pin<&mut AppBridge>, id: &QString);

        /// 读取单条规则的完整配置，返回 JSON 供编辑对话框填充。
        /// 规则不存在时返回按 `listen` 等字段留空的新规则模板。
        #[qinvokable]
        #[cxx_name = "ruleJson"]
        fn rule_json(self: &AppBridge, id: &QString) -> QString;

        /// 客户端接入这条规则要用的设置，JSON 对象 `{text, hint}`：`text` 供粘贴，含凭据；
        /// `hint` 说该粘贴到哪里，不含。规则没有固定端口时 `text` 为空。
        #[qinvokable]
        #[cxx_name = "clientSetup"]
        fn client_setup(self: &AppBridge, id: &QString) -> QString;

        /// 全局应用设置（语言、日志开关与级别、关闭到托盘），JSON 形式。
        #[qinvokable]
        #[cxx_name = "appConfigJson"]
        fn app_config_json(self: &AppBridge) -> QString;

        /// 替换全局应用设置，即时生效并落盘。
        #[qinvokable]
        #[cxx_name = "saveAppConfig"]
        fn save_app_config(self: Pin<&mut AppBridge>, json: &QString);

        /// 打开或关闭日志，即时生效并落盘。托盘菜单用。
        #[qinvokable]
        #[cxx_name = "enableLogging"]
        fn enable_logging(self: Pin<&mut AppBridge>, enabled: bool);

        /// 改日志级别（`error` | `warn` | `info` | `debug` | `trace`），即时生效并落盘。托盘菜单用。
        #[qinvokable]
        #[cxx_name = "selectLogLevel"]
        fn select_log_level(self: Pin<&mut AppBridge>, level: &QString);

        /// 托盘菜单里的规则列表，JSON 数组，按配置顺序，元素为
        /// `{id, name, enabled, status}`；`status` 取值同规则列表（`running` 等）。
        #[qinvokable]
        #[cxx_name = "ruleMenuJson"]
        fn rule_menu_json(self: &AppBridge) -> QString;

        /// 换用另一个配置文件：文件已存在就载入它，不存在就把当前配置存过去；
        /// 并记下这个位置，下次启动（GUI 与 CLI）照旧用它。填的就是当前文件时，
        /// 等于从磁盘重新载入一遍——在外面改过文件、或启动时它没能读出来，都用得上。
        ///
        /// 路径与文件本身的问题当场返回错误文案；返回空串表示已开始切换，
        /// 切换完成时发 `configChanged`。
        #[qinvokable]
        #[cxx_name = "applyConfigPath"]
        fn apply_config_path(self: Pin<&mut AppBridge>, path: &QString) -> QString;

        /// 重新载入当前的配置文件，完成时发 `configChanged`；没载入成就更新 `lastError`，
        /// 本来就没有能用的配置时则更新 `configError`。
        #[qinvokable]
        #[cxx_name = "reloadConfig"]
        fn reload_config(self: Pin<&mut AppBridge>);

        /// 这个路径上有没有文件。换配置文件之前据此问用户是要载入还是新建。
        #[qinvokable]
        #[cxx_name = "configPathExists"]
        fn config_path_exists(self: &AppBridge, path: &QString) -> bool;

        /// 文件对话框给的 URL 转成本地路径，不是本地文件时返回空串。
        #[qinvokable]
        #[cxx_name = "urlToPath"]
        fn url_to_path(self: &AppBridge, url: &QUrl) -> QString;

        /// 某个文件所在目录的 URL，给文件对话框当初始目录。
        #[qinvokable]
        #[cxx_name = "folderUrl"]
        fn folder_url(self: &AppBridge, path: &QString) -> QUrl;

        /// 当前这个程序是否已登记为开机自启。每次都去问系统，
        /// 用户在系统设置里关掉的，这里也能看出来。
        #[qinvokable]
        #[cxx_name = "autostartEnabled"]
        fn autostart_enabled(self: &AppBridge) -> bool;

        /// 登记或撤销开机自启，返回是否成功；失败原因写进 `lastError`。
        #[qinvokable]
        #[cxx_name = "setAutostart"]
        fn set_autostart(self: Pin<&mut AppBridge>, enabled: bool) -> bool;

        /// 按当前语言取词条，QML 的界面文案全部经此获取，
        /// 使语言切换无需重启即可生效。
        #[qinvokable]
        fn tr(self: &AppBridge, key: &QString) -> QString;

        /// 带占位符的词条，如 `运行中 {count} / {total}`。
        /// `args_json` 为 JSON 对象，键名对应大括号里的占位符：
        /// `trFmt("gui.running_count", JSON.stringify({count: 2, total: 5}))`。
        /// 走 JSON 是为了跟规则、设置一致——桥上只传字符串，不传结构体。
        #[qinvokable]
        #[cxx_name = "trFmt"]
        fn tr_fmt(self: &AppBridge, key: &QString, args_json: &QString) -> QString;

        /// 可选语言列表，JSON 数组，元素为 `{tag, name}`。
        #[qinvokable]
        #[cxx_name = "languageList"]
        fn language_list(self: &AppBridge) -> QString;

        /// 停止全部规则，等正在传输的响应收尾，然后请求退出。确认由 QML 侧的对话框负责。
        #[qinvokable]
        fn quit(self: Pin<&mut AppBridge>);

        /// 全部规则已停妥、响应也传完了（或等到了上限）时发出，QML 侧接 `Qt.quit()`。
        ///
        /// 退出经由信号而非 `std::process::exit`：让 Qt 自己走完事件循环的
        /// 收尾，否则 tokio 任务可能在连接写到一半时被直接掐断。
        /// （cxx-qt-lib 0.7 没有 `QCoreApplication::exit` 绑定，只能这么走。）
        #[qsignal]
        #[cxx_name = "quitRequested"]
        fn quit_requested(self: Pin<&mut AppBridge>);

        /// 又有人启动了本程序（单实例守卫拦下的那一次），QML 接住后把窗口唤到前台。
        #[qsignal]
        #[cxx_name = "showRequested"]
        fn show_requested(self: Pin<&mut AppBridge>);

        /// 清除 `lastError`。界面上的提示条关掉时调用，
        /// 免得同一条错误在下次操作成功前一直挂着。
        #[qinvokable]
        #[cxx_name = "clearError"]
        fn clear_error(self: Pin<&mut AppBridge>);
    }

    impl cxx_qt::Constructor<()> for AppBridge {}
    impl cxx_qt::Threading for AppBridge {}
}

use cxx_qt::Threading;

/// `Constructor<()>` 由 `Initialize` 的 blanket impl 提供，所以必须实现它。
///
/// 字段本身由 `Default` 从 `shared` 取好；这里只接上单实例守卫的唤起通道。
impl cxx_qt::Initialize for qobject::AppBridge {
    fn initialize(self: Pin<&mut Self>) {
        let Some(rx) = shared::take_show_rx() else {
            return;
        };
        let qt_thread = self.qt_thread();
        std::thread::spawn(move || {
            // recv 失败说明发送端随监听线程一起没了，循环该结束。
            while rx.recv().is_ok() {
                if qt_thread.queue(|bridge| bridge.show_requested()).is_err() {
                    break;
                }
            }
        });
    }
}

impl qobject::AppBridge {
    fn set_rule_enabled(self: Pin<&mut Self>, id: &QString, enabled: bool) {
        let id_str = id.to_string();
        self.spawn_rule_op(move |engine| async move {
            switch_result(engine.set_rule_enabled(&id_str, enabled).await?)
        });
    }

    fn start_all(self: Pin<&mut Self>) {
        self.spawn_rule_op(|engine| async move { switch_result(engine.set_all_enabled(true).await) });
    }

    fn stop_all(self: Pin<&mut Self>) {
        self.spawn_rule_op(|engine| async move { switch_result(engine.set_all_enabled(false).await) });
    }

    fn start_enabled(self: Pin<&mut Self>) {
        self.spawn_rule_op(|engine| async move { start_result(engine.start_enabled().await) });
    }

    fn rule_warnings(&self, json: &QString) -> QString {
        // 正填到一半的表单未必解析得了，那时没什么可提醒的。
        let warnings = serde_json::from_str::<aoproxy_core::Rule>(&json.to_string())
            .map(|rule| rule.warnings())
            .unwrap_or_default();
        json_qstring(&warnings)
    }

    /// 保存规则。没存下的原因都交给对话框显示，它此时还开着。
    fn save_rule(self: Pin<&mut Self>, json: &QString, is_new: bool) {
        let rule = match serde_json::from_str::<aoproxy_core::Rule>(&json.to_string()) {
            Ok(rule) => rule,
            Err(e) => {
                self.rule_saved(QString::from(form_error(&e).as_str()));
                return;
            }
        };
        let Some(engine) = shared::engine() else {
            self.rule_saved(QString::from(i18n::tr("gui.no_config")));
            return;
        };
        let qt_thread = self.qt_thread();
        tokio::spawn(async move {
            let result = store_rule(&engine, rule, is_new).await;
            qt_thread
                .queue(move |mut bridge| {
                    let error = match result {
                        Ok(started) => {
                            bridge.as_mut().report(started);
                            String::new()
                        }
                        Err(failure) => {
                            bridge.as_mut().note(&failure);
                            failure.text
                        }
                    };
                    bridge.as_mut().refresh_state();
                    bridge.as_mut().status_changed();
                    bridge.rule_saved(QString::from(error.as_str()));
                })
                .ok();
        });
    }

    fn delete_rule(self: Pin<&mut Self>, id: &QString) {
        let id_str = id.to_string();
        self.spawn_rule_op(move |engine| async move {
            Ok(engine.remove_rule(&id_str).await?)
        });
    }

    /// 取单条规则的 JSON。ID 为空或查不到时返回新建用的模板，
    /// 这样编辑对话框只有一条填充路径，不必区分新建与修改。
    fn rule_json(&self, id: &QString) -> QString {
        let id_str = id.to_string();
        let rule = shared::engine()
            .and_then(|e| e.config().rule(&id_str).cloned())
            .unwrap_or_else(default_rule);
        json_qstring(&rule)
    }

    fn client_setup(&self, id: &QString) -> QString {
        let setting = shared::engine()
            .and_then(|e| e.config().rule(&id.to_string()).cloned())
            .and_then(|rule| rule.client_setting(true));
        let (text, hint) = match setting {
            Some(s) => (s.paste_text(Shell::native()), s.paste_hint(Shell::native())),
            None => (String::new(), i18n::tr("gui.no_setup").to_owned()),
        };
        json_qstring(&serde_json::json!({ "text": text, "hint": hint }))
    }

    fn app_config_json(&self) -> QString {
        json_qstring(&current_app())
    }

    /// 应用全局设置（设置页整份发来）。
    fn save_app_config(self: Pin<&mut Self>, json: &QString) {
        match serde_json::from_str::<AppConfig>(&json.to_string()) {
            Ok(app) => self.apply_app(app),
            Err(e) => self.report(Err(Failure::from_text(&form_error(&e)))),
        }
    }

    fn enable_logging(self: Pin<&mut Self>, enabled: bool) {
        let app = AppConfig {
            logging_enabled: enabled,
            ..current_app()
        };
        self.apply_app(app);
    }

    fn select_log_level(self: Pin<&mut Self>, level: &QString) {
        // 级别名与配置文件里的写法相同，按同一套反序列化规则解析。
        let level = serde_json::Value::String(level.to_string());
        match serde_json::from_value::<LogLevel>(level) {
            Ok(log_level) => {
                let app = AppConfig {
                    log_level,
                    ..current_app()
                };
                self.apply_app(app);
            }
            Err(e) => self.report(Err(Failure::from_text(&form_error(&e)))),
        }
    }

    fn rule_menu_json(&self) -> QString {
        let items: Vec<_> = shared::engine()
            .map(|engine| {
                engine
                    .config()
                    .rules
                    .iter()
                    .map(|rule| {
                        let status = engine.rule_status(&rule.id).unwrap_or(RuleStatus::Stopped);
                        serde_json::json!({
                            "id": rule.id,
                            "name": rule.name,
                            "enabled": rule.enabled,
                            "status": status_tag(&status),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        json_qstring(&items)
    }

    fn apply_config_path(self: Pin<&mut Self>, path: &QString) -> QString {
        let text = path.to_string();
        let path = PathBuf::from(text.trim());
        if path.as_os_str().is_empty() {
            return QString::from(i18n::tr("gui.config_path_empty"));
        }
        // 相对路径相对的是进程的工作目录，而 GUI 的工作目录取决于从哪儿启动的，
        // 同一个写法两次启动可能指向两个文件。
        if !path.is_absolute() {
            return QString::from(i18n::tr("gui.config_path_relative"));
        }

        // 重新载入当前文件时不动位置记录：本次可能是用 `-c` 临时指定的，不该就此记住。
        // 位置记录本身坏了则正好借机写好。
        let relocate = path_qstring(&path) != *self.as_ref().config_path()
            || config::resolve_config_path(None).is_err();
        let prepared = prepare_config(&path).and_then(|file| {
            if relocate {
                config::set_config_location(&path)?;
            }
            Ok(file)
        });
        match prepared {
            Ok(file) => {
                self.switch_to(file);
                QString::default()
            }
            Err(e) => QString::from(e.localized().as_str()),
        }
    }

    fn reload_config(self: Pin<&mut Self>) {
        let engine = shared::engine();
        let loaded = match &engine {
            Some(engine) => engine.config_path().map_or_else(
                || Err(Error::ConfigDirUnavailable),
                |path| ConfigFile::load(&path),
            ),
            None => load_at_launch(),
        };
        match loaded {
            Ok(file) => self.switch_to(file),
            Err(e) if engine.is_none() => {
                self.set_config_error(QString::from(e.localized().as_str()));
            }
            Err(e) => self.report(Err(e.into())),
        }
    }

    fn config_path_exists(&self, path: &QString) -> bool {
        Path::new(path.to_string().trim()).exists()
    }

    fn url_to_path(&self, url: &QUrl) -> QString {
        // Qt 给的是正斜杠；换成本平台的写法，设置页上显示的才是用户熟悉的样子。
        url.to_local_file()
            .map(|p| PathBuf::from(p.to_string()))
            .map(|p| path_qstring(&std::path::absolute(&p).unwrap_or(p)))
            .unwrap_or_default()
    }

    fn folder_url(&self, path: &QString) -> QUrl {
        let path = PathBuf::from(path.to_string());
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(&path);
        QUrl::from_local_file(&path_qstring(dir))
    }

    fn autostart_enabled(&self) -> bool {
        autostart::is_enabled().unwrap_or(false)
    }

    fn set_autostart(self: Pin<&mut Self>, enabled: bool) -> bool {
        match autostart::set_enabled(enabled) {
            Ok(()) => {
                self.report(Ok(()));
                true
            }
            Err(e) => {
                self.report(Err(e.into()));
                false
            }
        }
    }

    fn tr(&self, key: &QString) -> QString {
        QString::from(i18n::tr(&key.to_string()))
    }

    /// 占位符替换。参数值按 JSON 原样取字符串：数字用 `to_string`，
    /// 字符串去掉引号，其余（数组、对象）用紧凑 JSON——占位符里塞复杂结构
    /// 属于用错了，但也不至于让整条文案变空。
    fn tr_fmt(&self, key: &QString, args_json: &QString) -> QString {
        let parsed: serde_json::Value =
            serde_json::from_str(&args_json.to_string()).unwrap_or(serde_json::Value::Null);
        let owned: Vec<(String, String)> = match parsed {
            serde_json::Value::Object(map) => map
                .into_iter()
                .map(|(k, v)| {
                    let text = match v {
                        serde_json::Value::String(s) => s,
                        other => other.to_string(),
                    };
                    (k, text)
                })
                .collect(),
            _ => Vec::new(),
        };
        let args: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        QString::from(i18n::tr_args(&key.to_string(), &args).as_str())
    }

    /// 语言下拉框的数据源。`native_name` 用各语言自己的写法，
    /// 用户在看不懂当前界面语言时也能找到自己的那一项。
    fn language_list(&self) -> QString {
        let items: Vec<_> = aoproxy_core::Language::ALL
            .iter()
            .map(|lang| {
                serde_json::json!({ "tag": lang.tag(), "name": lang.native_name() })
            })
            .collect();
        json_qstring(&items)
    }

    fn clear_error(self: Pin<&mut Self>) {
        self.report(Ok(()));
    }

    /// 退出：先停全部规则，再等正在流式返回的响应收尾（有上限），否则 Agent 会在回答到
    /// 一半时断线。刚改的设置也要等它写完盘。
    fn quit(self: Pin<&mut Self>) {
        let qt_thread = self.qt_thread();
        tokio::spawn(async move {
            if let Some(engine) = shared::engine() {
                engine.stop_all().await;
                engine.drain().await;
            }
            while PENDING_SAVES.load(Ordering::Acquire) > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            qt_thread
                .queue(|mut bridge| {
                    bridge.as_mut().refresh_state();
                    bridge.quit_requested();
                })
                .ok();
        });
    }
}

// ─────────────────────── 内部辅助 ───────────────────────

impl qobject::AppBridge {
    /// 在 tokio 上跑一个规则操作，完成后回 Qt 线程反馈错误、刷新状态并通知界面。
    ///
    /// 改动运行状态的入口都走这里，保证「操作 → 反馈 → 刷新」三步齐全：
    /// 漏掉刷新会让界面停在旧状态，漏掉反馈会让失败静静消失。
    fn spawn_rule_op<F, Fut>(self: Pin<&mut Self>, op: F)
    where
        F: FnOnce(Arc<Engine>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<(), Failure>> + Send,
    {
        let Some(engine) = shared::engine() else {
            // 配置没读出来，没有引擎可操作。说一声，免得点了没反应。
            self.report(Err(Failure::from_text(i18n::tr("gui.no_config"))));
            return;
        };
        let qt_thread = self.qt_thread();
        tokio::spawn(async move {
            let result = op(engine).await;
            qt_thread
                .queue(move |mut bridge| {
                    bridge.as_mut().report(result);
                    bridge.as_mut().refresh_state();
                    bridge.status_changed();
                })
                .ok();
        });
    }

    /// 换上一份已经读出来的配置文件，完成后通知整个界面。
    fn switch_to(self: Pin<&mut Self>, file: ConfigFile) {
        let qt_thread = self.qt_thread();
        tokio::spawn(async move {
            let path = file.path.clone();
            let result = match shared::engine() {
                Some(engine) => start_result(engine.switch_config(file).await),
                // 启动时配置没读出来，至今还没有引擎：用新配置建一个。
                None => {
                    file.config.app.apply();
                    let engine = Arc::new(Engine::from_file(file));
                    shared::set_engine(Arc::clone(&engine));
                    start_result(engine.start_enabled().await)
                }
            };
            qt_thread
                .queue(move |mut bridge| {
                    bridge.as_mut().set_config_path(path_qstring(&path));
                    bridge.as_mut().set_config_error(QString::default());
                    bridge.as_mut().report(result);
                    bridge.as_mut().sync_app_state();
                    bridge.as_mut().refresh_state();
                    bridge.as_mut().config_changed();
                    bridge.status_changed();
                })
                .ok();
        });
    }

    /// 把操作结果写进 `lastError`：成功清空，失败填原因。
    /// 每次都写是有意的——不清空的话，上一次的失败会一直挂在界面上。
    fn report(mut self: Pin<&mut Self>, result: Result<(), Failure>) {
        let text = match result {
            Ok(()) => {
                self.as_mut().set_config_stale(false);
                String::new()
            }
            Err(failure) => {
                self.as_mut().note(&failure);
                failure.text
            }
        };
        self.set_last_error(QString::from(text.as_str()));
    }

    /// 没存下的记进日志：界面上的提示一关就没了，事后得查得到。
    fn note(self: Pin<&mut Self>, failure: &Failure) {
        if failure.not_saved {
            tracing::warn!("{}", failure.text);
        }
        self.set_config_stale(failure.stale);
    }

    /// 操作完成后重取运行计数与配置问题。
    fn refresh_state(mut self: Pin<&mut Self>) {
        let count = shared::engine().map_or(0, |e| e.running_count() as i32);
        self.as_mut().set_running_count(count);
        self.set_config_warning(config_warning());
    }

    /// 应用全局设置：语言、日志开关与级别当场生效并同步各属性，写盘放到后台——
    /// 磁盘忙时可能要等上几秒，界面不能陪着卡住。
    ///
    /// 设置页与托盘菜单都走这里：两边改的是同一份设置，属性一变另一边就跟着变。
    fn apply_app(mut self: Pin<&mut Self>, app: AppConfig) {
        match shared::engine() {
            Some(engine) => {
                engine.set_app_config(app);
                PENDING_SAVES.fetch_add(1, Ordering::AcqRel);
                let qt_thread = self.qt_thread();
                tokio::task::spawn_blocking(move || {
                    let result = engine.save_app_config().map_err(Failure::from);
                    PENDING_SAVES.fetch_sub(1, Ordering::AcqRel);
                    qt_thread.queue(move |bridge| bridge.report(result)).ok();
                });
            }
            // 配置没读出来，存不了盘；完整设置保留在内存，关闭到托盘同样即时生效。
            None => {
                app.apply();
                shared::set_fallback_app(app);
            }
        }
        self.as_mut().sync_app_state();
        self.status_changed();
    }

    /// 应用设置可能刚变过（改了设置、换了配置文件）：把属性镜像对齐到当前值。
    ///
    /// 语言那一项总是重发 `languageChanged`：属性变化会让 QML 里所有经辅助函数取的
    /// 文案重算，信号则供需要手动刷新的地方（如托盘菜单）使用。日志两项由属性的
    /// setter 在值真的变了时才发信号。
    fn sync_app_state(mut self: Pin<&mut Self>) {
        let app = current_app();
        self.as_mut().set_logging_enabled(app.logging_enabled);
        self.as_mut()
            .set_log_level(QString::from(app.log_level.to_string().as_str()));
        let tag = QString::from(i18n::language().tag());
        self.as_mut().set_language(tag);
        self.language_changed();
    }
}

/// 当前的应用设置。没有引擎时读取完整的内存副本；引擎恢复后自动改读其配置。
fn current_app() -> AppConfig {
    shared::current_config().app
}

/// 还没写完盘的应用设置改动数，退出前要等它归零。
static PENDING_SAVES: AtomicUsize = AtomicUsize::new(0);

/// 操作失败的说明。
struct Failure {
    /// 面向用户的原因。
    text: String,
    /// 改动没能写进配置文件。
    not_saved: bool,
    /// 没写进去是因为文件在别处被改过，重新载入之后才能再存。
    stale: bool,
}

impl Failure {
    fn from_text(text: &str) -> Self {
        Self { text: text.to_owned(), not_saved: false, stale: false }
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        let stale = matches!(e, Error::ConfigChangedOnDisk(_));
        Self {
            text: e.localized(),
            not_saved: stale || matches!(e, Error::ConfigWrite { .. } | Error::ConfigRead { .. }),
            stale,
        }
    }
}

/// 一批规则启动之后的结果。失败的各自在卡片上写着原因，多于一条时只说个总数，
/// 免得把一串原因堆到界面的提示条上。
fn start_result(mut errors: Vec<(String, Error)>) -> Result<(), Failure> {
    match errors.len() {
        0 => Ok(()),
        1 => Err(errors.remove(0).1.into()),
        n => Err(Failure::from_text(&i18n::tr_args(
            "gui.start_failed_many",
            &[("count", &n.to_string())],
        ))),
    }
}

/// 拨动开关之后的结果。没存下的先说：启动失败的原因卡片上还有，这个别处看不到。
fn switch_result(switched: Switched) -> Result<(), Failure> {
    let Some(e) = switched.not_saved else {
        return start_result(switched.failed);
    };
    let failure = Failure::from(e);
    Err(Failure {
        text: i18n::tr_args("gui.switch_not_saved", &[("reason", &failure.text)]),
        ..failure
    })
}

/// 保存一条规则。`Err` 是没存下的原因；`Ok` 里是存下之后启动的结果。
async fn store_rule(
    engine: &Engine,
    rule: aoproxy_core::Rule,
    is_new: bool,
) -> Result<Result<(), Failure>, Failure> {
    // 按 ID 覆盖会把已有的那条规则悄无声息地换掉。
    if is_new && engine.config().rule(&rule.id).is_some() {
        return Err(Error::DuplicateRuleId(rule.id).into());
    }
    // 证书与私钥是否配对要读盘解析，引擎的校验里没有，趁对话框还开着时查。
    if let Some(tls) = &rule.tls {
        tls.verify_pair()?;
    }
    let start_error = engine.upsert_rule(rule).await?;
    Ok(start_error.map_or(Ok(()), |e| Err(e.into())))
}

/// 配置内容的问题，没有则为空串。只说第一处，其余报个数。
fn config_warning() -> QString {
    let problems = shared::engine().map(|e| e.config().problems()).unwrap_or_default();
    let text = match problems.as_slice() {
        [] => return QString::default(),
        [only] => only.localized(),
        [first, rest @ ..] => i18n::tr_args(
            "gui.config_problems",
            &[("first", &first.localized()), ("count", &rest.len().to_string())],
        ),
    };
    QString::from(text.as_str())
}

/// 换配置文件前的准备：文件已存在就读出来，不存在就把当前配置存过去（换个地方放）。
/// 读不出来或存不进去都在这里报错，此时还什么都没改。
fn prepare_config(path: &Path) -> aoproxy_core::Result<ConfigFile> {
    if path.exists() {
        return ConfigFile::load(path);
    }
    ConfigFile::create(path, shared::current_config())
}

/// 启动时没读出来的那个配置文件，再读一遍。当时若是位置记录本身坏了，它不修好就不算数：
/// 默认位置上的文件并不是用户选定的那个。
fn load_at_launch() -> aoproxy_core::Result<ConfigFile> {
    let launch = shared::launch().ok_or(Error::ConfigDirUnavailable)?;
    let path = if launch.config_path == launch.default_config_path {
        config::resolve_config_path(None)?
    } else {
        launch.config_path.clone()
    };
    ConfigFile::load(&path)
}

/// 桥上的结构化数据一律走 JSON。
fn json_qstring<T: serde::Serialize>(value: &T) -> QString {
    QString::from(serde_json::to_string(value).unwrap_or_default().as_str())
}

fn path_qstring(path: &Path) -> QString {
    QString::from(path.display().to_string().as_str())
}

/// 表单数据解析失败的文案。
///
/// 这类失败不走 `aoproxy_core::Error`：核心的错误类型描述的是配置文件与运行期的
/// 问题，而这里坏掉的是 QML 传过来的 JSON——属于桥接层自己的事，硬塞进
/// `ConfigParse`（它要的是文件路径和 TOML 错误）只会让文案不知所云。
fn form_error(e: &serde_json::Error) -> String {
    i18n::tr_args("gui.form_invalid", &[("reason", &e.to_string())])
}

/// 从 8080 起第一个没被别的规则或程序占用的端口。找不到就还是 8080，保存时会报冲突。
fn free_port() -> u16 {
    let config = shared::current_config();
    let taken: Vec<u16> = config
        .rules
        .iter()
        .filter_map(|r| config::parse_listen(&r.listen).ok())
        .map(|addr| addr.port())
        .collect();
    (8080..8180)
        .find(|port| {
            !taken.contains(port) && std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok()
        })
        .unwrap_or(8080)
}

/// 新建规则的默认值：关着、监听回环、反向模式转发到 Anthropic、直连出网。
///
/// 回环而非 `0.0.0.0`：新规则默认只对本机开放，用户想暴露到公网得自己改。关着与配置
/// 文件里不写 `enabled` 的默认一致：没被打开过的规则不会自己跑起来。
fn default_rule() -> aoproxy_core::Rule {
    aoproxy_core::Rule {
        id: String::new(),
        name: String::new(),
        enabled: false,
        mode: aoproxy_core::Mode::Reverse,
        listen: format!("127.0.0.1:{}", free_port()),
        target: Some("https://api.anthropic.com".to_owned()),
        upstream: aoproxy_core::Upstream::default(),
        tls: None,
        auth: aoproxy_core::AuthConfig::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::i18n;

    /// QML 里引用的词条与桥上的成员都是字符串或动态查找，写错了构建照样通过，
    /// 跑起来才变成一截键名或一句 undefined。
    #[test]
    fn qml_only_uses_what_exists() {
        // 桥上的名字：`cxx_name = "x"`，没写它的就是 Rust 里的原名。
        let source = include_str!("app.rs");
        let named = |name: &str| {
            source.contains(&format!("cxx_name = \"{name}\""))
                || source.contains(&format!("fn {name}(self"))
                || source.contains(&format!("#[qproperty(QString, {name})]"))
        };
        let word = |s: &str| -> String {
            s.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect()
        };

        let mut members = 0;
        let mut keys = 0;
        for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/qml")).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_none_or(|e| e != "qml") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let code = text.lines().filter(|l| !l.trim_start().starts_with("//"));
            for line in code {
                for rest in line.split("bridge.").skip(1) {
                    let member = word(rest);
                    assert!(named(&member), "{}: bridge.{member}", path.display());
                    members += 1;
                }
                for literal in line.split('"').skip(1).step_by(2) {
                    let is_key = literal.split_once('.').is_some_and(|(section, key)| {
                        ["app", "auth", "gui", "mode", "upstream", "valid"].contains(&section)
                            && !key.is_empty()
                            && word(key) == key
                    });
                    if is_key {
                        // 查不到时 tr 原样返回键名。
                        assert_ne!(i18n::tr(literal), literal, "{}", path.display());
                        keys += 1;
                    }
                }
            }
        }
        assert!(members > 50 && keys > 80, "扫描没有生效：{members} / {keys}");
    }
}
